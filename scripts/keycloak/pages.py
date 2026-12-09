#!/usr/bin/env python3
import base64
import html
import json
import re
import sys

USAGE = """usage: scripts/keycloak/pages.py COMMAND [ARGUMENT] < input

Reads what Keycloak and EggDB answer during the Keycloak check, and makes the forged messages
EggDB must refuse. Standard library only.

  form-action               the action URL of the login form in the HTML page
  input-value NAME          the value of the form input named NAME in the HTML page
  ticket                    the one-time EggDB SAML ticket in the HTML page
  json-field NAME           the top-level field NAME of a JSON document
  idp-certificate           the PEM of the signing certificate in a SAML IdP descriptor
  saml-rename NAME          the base64 SAMLResponse with its NameID changed to NAME
  saml-wrap NAME            the base64 SAMLResponse with an unsigned assertion for NAME put before
                            the signed one, and the signed one moved into Extensions
  saml-prepend NAME         the base64 SAMLResponse with an unsigned assertion for NAME put before
                            the signed one
  jwt-claim CLAIM VALUE     the JWT with its payload's CLAIM set to VALUE and the signature kept
"""

ASSERTION = re.compile(r"<(?P<prefix>[\w.-]+:)?Assertion\b.*?</(?P=prefix)?Assertion>", re.DOTALL)
SIGNATURE = re.compile(r"<(?P<prefix>[\w.-]+:)?Signature\b.*?</(?P=prefix)?Signature>", re.DOTALL)
NAME_ID = re.compile(r"(<(?P<prefix>[\w.-]+:)?NameID\b[^>]*>)[^<]*(</(?P=prefix)?NameID>)")
ID = re.compile(r'\bID="[^"]*"')
STATUS_START = re.compile(r"<(?:[\w.-]+:)?Status\b")


def fail(message):
    sys.stderr.write(message + "\n")
    sys.exit(1)


def attribute_of(tag, name):
    found = re.search(r'\b' + re.escape(name) + r'\s*=\s*"([^"]*)"', tag, re.IGNORECASE)
    return html.unescape(found.group(1)) if found else None


def form_action(page):
    for form in re.finditer(r"<form\b[^>]*>", page, re.IGNORECASE):
        action = attribute_of(form.group(0), "action")
        if action:
            return action
    fail("the page has no form with an action")


def input_value(page, name):
    for tag in re.finditer(r"<input\b[^>]*>", page, re.IGNORECASE):
        if (attribute_of(tag.group(0), "name") or "") == name:
            return attribute_of(tag.group(0), "value") or ""
    fail(f"the page has no input named {name}")


def decoded_response(posted):
    return base64.b64decode(posted.strip()).decode("utf-8")


def encoded_response(xml):
    return base64.b64encode(xml.encode("utf-8")).decode("ascii")


def signed_assertion(xml):
    found = ASSERTION.search(xml)
    if not found:
        fail("the SAML response holds no assertion")
    return found


def unsigned_copy(assertion, name):
    copy = SIGNATURE.sub("", assertion, count=1)
    copy = ID.sub('ID="_eggdb_check_forged"', copy, count=1)
    return NAME_ID.sub(lambda match: match.group(1) + html.escape(name) + match.group(3), copy, count=1)


def base64url_decode(text):
    return base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))


def base64url_encode(data):
    return base64.urlsafe_b64encode(data).decode("ascii").rstrip("=")


def main():
    if len(sys.argv) < 2:
        fail(USAGE)
    command, arguments = sys.argv[1], sys.argv[2:]
    text = sys.stdin.read()
    if command == "form-action":
        print(form_action(text))
    elif command == "input-value" and len(arguments) == 1:
        print(input_value(text, arguments[0]))
    elif command == "ticket":
        found = re.search(r"eggdb_saml_[0-9a-f]{64}", text)
        if not found:
            fail("the page shows no ticket")
        print(found.group(0))
    elif command == "json-field" and len(arguments) == 1:
        print(json.loads(text)[arguments[0]])
    elif command == "idp-certificate":
        found = re.search(r"<(?:[\w.-]+:)?X509Certificate>\s*([A-Za-z0-9+/=\s]+?)\s*</(?:[\w.-]+:)?X509Certificate>", text)
        if not found:
            fail("the descriptor holds no certificate")
        body = "".join(found.group(1).split())
        lines = [body[at:at + 64] for at in range(0, len(body), 64)]
        print("-----BEGIN CERTIFICATE-----\n" + "\n".join(lines) + "\n-----END CERTIFICATE-----")
    elif command == "saml-rename" and len(arguments) == 1:
        xml = decoded_response(text)
        found = signed_assertion(xml)
        renamed = NAME_ID.sub(lambda match: match.group(1) + html.escape(arguments[0]) + match.group(3), found.group(0), count=1)
        print(encoded_response(xml[:found.start()] + renamed + xml[found.end():]))
    elif command == "saml-prepend" and len(arguments) == 1:
        xml = decoded_response(text)
        found = signed_assertion(xml)
        forged = unsigned_copy(found.group(0), arguments[0])
        print(encoded_response(xml[:found.start()] + forged + xml[found.start():]))
    elif command == "saml-wrap" and len(arguments) == 1:
        xml = decoded_response(text)
        found = signed_assertion(xml)
        forged = unsigned_copy(found.group(0), arguments[0])
        without = xml[:found.start()] + forged + xml[found.end():]
        status = STATUS_START.search(without)
        if not status:
            fail("the SAML response has no Status")
        prefix = re.search(r"<([\w.-]+:)?Response\b", without)
        protocol = prefix.group(1) if prefix and prefix.group(1) else ""
        extensions = f"<{protocol}Extensions>{found.group(0)}</{protocol}Extensions>"
        print(encoded_response(without[:status.start()] + extensions + without[status.start():]))
    elif command == "jwt-claim" and len(arguments) == 2:
        header, payload, signature = text.strip().split(".")
        claims = json.loads(base64url_decode(payload))
        claims[arguments[0]] = arguments[1]
        changed = base64url_encode(json.dumps(claims, separators=(",", ":")).encode("utf-8"))
        print(f"{header}.{changed}.{signature}")
    else:
        fail(USAGE)


if __name__ == "__main__":
    main()
