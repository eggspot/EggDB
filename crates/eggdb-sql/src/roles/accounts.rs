//! What a role's account keeps beside its rights: when its password was set and expires, its
//! earlier passwords, failed sign-ins and locks, a second password during a change, whether it
//! inherits the rights of its roles, which of them are active when it signs in, and the policy or
//! profile that rules all this.

use super::{RoleOptions, StoredRole, stored_role};
use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::{KeyValueRead, KeyValueStore, KeyValueWrite, ScanDirection};
use eggdb_auth::scram::ScramVerifier;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::Arc;

const ACCOUNT_SPACE: u8 = 0x34;
const PROFILE_SPACE: u8 = 0x35;
const RECORD_VERSION: u8 = 1;
const DAY_MICROS: i64 = 86_400_000_000;
const SECOND_MICROS: i64 = 1_000_000;
const MOST_KEPT_PASSWORDS: usize = 100;
const WINDOWS_LEAST_LENGTH: usize = 8;

/// The profile every account without one of its own follows.
pub(crate) const DEFAULT_PROFILE: &str = "default";
/// A lock that only `ACCOUNT UNLOCK` ends.
pub(crate) const UNTIL_UNLOCKED: i64 = i64::MAX;

/// The rules for an account's password; a rule that is `None` is left to the profile, and to the
/// profile `default` after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct PasswordPolicy {
    pub(crate) least_length: Option<u32>,
    pub(crate) least_mixed_case: Option<u32>,
    pub(crate) least_digits: Option<u32>,
    pub(crate) least_special: Option<u32>,
    /// Whether the password must differ from the account's name.
    pub(crate) differs_from_name: Option<u32>,
    /// Whether SQL Server's `CHECK_POLICY` holds: eight characters of three kinds, without the name.
    pub(crate) windows_rules: Option<u32>,
    /// How many days a password is good for; 0 is for ever.
    pub(crate) lifetime_days: Option<u32>,
    /// How many days longer an expired one may still sign in.
    pub(crate) grace_days: Option<u32>,
    /// How many of the last passwords may not come back.
    pub(crate) reuse_times: Option<u32>,
    /// For how many days a password may not come back.
    pub(crate) reuse_days: Option<u32>,
    /// After how many failed sign-ins in a row the account is locked; 0 is never.
    pub(crate) failed_attempts: Option<u32>,
    /// For how many seconds it is locked then; 0 is until someone unlocks it.
    pub(crate) lock_seconds: Option<u32>,
}

impl PasswordPolicy {
    fn rules(&self) -> [Option<u32>; 12] {
        [
            self.least_length,
            self.least_mixed_case,
            self.least_digits,
            self.least_special,
            self.differs_from_name,
            self.windows_rules,
            self.lifetime_days,
            self.grace_days,
            self.reuse_times,
            self.reuse_days,
            self.failed_attempts,
            self.lock_seconds,
        ]
    }

    fn of_rules(rules: [Option<u32>; 12]) -> Self {
        let [
            least_length,
            least_mixed_case,
            least_digits,
            least_special,
            differs_from_name,
            windows_rules,
            lifetime_days,
            grace_days,
            reuse_times,
            reuse_days,
            failed_attempts,
            lock_seconds,
        ] = rules;
        Self {
            least_length,
            least_mixed_case,
            least_digits,
            least_special,
            differs_from_name,
            windows_rules,
            lifetime_days,
            grace_days,
            reuse_times,
            reuse_days,
            failed_attempts,
            lock_seconds,
        }
    }

    /// This policy with the rules it leaves out taken from `other`.
    pub(crate) fn or(&self, other: &Self) -> Self {
        let (mine, theirs) = (self.rules(), other.rules());
        let mut rules = [None; 12];
        for (at, rule) in rules.iter_mut().enumerate() {
            *rule = mine[at].or(theirs[at]);
        }
        Self::of_rules(rules)
    }

    fn encode(&self, out: &mut Vec<u8>) {
        for rule in self.rules() {
            out.extend_from_slice(&rule.unwrap_or(u32::MAX).to_be_bytes());
        }
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (words, []) = bytes.as_chunks::<4>() else {
            return None;
        };
        let words: &[[u8; 4]; 12] = words.try_into().ok()?;
        Some(Self::of_rules(words.map(|word| {
            Some(u32::from_be_bytes(word)).filter(|rule| *rule != u32::MAX)
        })))
    }
}

/// Which of the roles granted to an account are active when it signs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DefaultRoles {
    All,
    None,
    Named(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct RoleAccount {
    pub(crate) creates_roles: bool,
    /// Whether it has the rights of its roles only after `SET ROLE` (`NOINHERIT`).
    pub(crate) keeps_apart: bool,
    pub(crate) replicates: bool,
    /// Whether an administrator locked it (`ACCOUNT LOCK`).
    pub(crate) locked: bool,
    /// Whether the password must be changed at the next sign-in.
    pub(crate) must_change: bool,
    pub(crate) valid_until: Option<i64>,
    pub(crate) password_set: Option<i64>,
    pub(crate) failures: u32,
    /// Until when failed sign-ins locked it.
    pub(crate) locked_until: Option<i64>,
    /// The verifier of the password that is still good beside the present one.
    pub(crate) second_password: Option<String>,
    /// The earlier passwords' verifiers and when each was replaced, the newest first.
    pub(crate) earlier: Vec<(i64, String)>,
    pub(crate) default_roles: Option<DefaultRoles>,
    /// The roles it may grant to others (`WITH ADMIN OPTION`).
    pub(crate) administers: Vec<String>,
    pub(crate) policy: PasswordPolicy,
    pub(crate) profile: Option<String>,
}

/// What `CREATE USER`, `ALTER USER` and the like change of an account.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct AccountChanges {
    pub(crate) creates_roles: Option<bool>,
    pub(crate) inherits: Option<bool>,
    pub(crate) replicates: Option<bool>,
    pub(crate) locked: Option<bool>,
    pub(crate) must_change: Option<bool>,
    pub(crate) valid_until: Option<Option<i64>>,
    /// Whether the present password stays good beside the new one.
    pub(crate) keeps_password: bool,
    /// Whether the second password stops being good.
    pub(crate) drops_second: bool,
    pub(crate) default_roles: Option<DefaultRoles>,
    pub(crate) policy: PasswordPolicy,
    pub(crate) profile: Option<String>,
    /// The roles that become members of a new role, and those that may also grant it.
    pub(crate) members: Vec<String>,
    pub(crate) administrators: Vec<String>,
    /// The present password, which someone who changes their own may be asked for.
    pub(crate) old_password: Option<String>,
}

fn damaged() -> SqlError {
    crate::encoding::corrupt("role account")
}

fn place(space: u8, name: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(space);
    key.extend_from_slice(name.as_bytes());
    key
}

const FLAGS: u8 = 1;
const VALID_UNTIL: u8 = 2;
const PASSWORD_SET: u8 = 3;
const FAILURES: u8 = 4;
const LOCKED_UNTIL: u8 = 5;
const SECOND_PASSWORD: u8 = 6;
const EARLIER: u8 = 7;
const DEFAULT_ROLE_KIND: u8 = 8;
const DEFAULT_ROLE: u8 = 9;
const ADMINISTERS: u8 = 10;
const POLICY: u8 = 11;
const PROFILE: u8 = 12;

fn put(out: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

impl RoleAccount {
    fn encode(&self) -> Vec<u8> {
        let mut out = vec![RECORD_VERSION];
        let flags = u8::from(self.creates_roles)
            | u8::from(self.keeps_apart) << 1
            | u8::from(self.replicates) << 2
            | u8::from(self.locked) << 3
            | u8::from(self.must_change) << 4;
        put(&mut out, FLAGS, &[flags]);
        for (tag, time) in [
            (VALID_UNTIL, self.valid_until),
            (PASSWORD_SET, self.password_set),
            (LOCKED_UNTIL, self.locked_until),
        ] {
            if let Some(time) = time {
                put(&mut out, tag, &time.to_be_bytes());
            }
        }
        if self.failures > 0 {
            put(&mut out, FAILURES, &self.failures.to_be_bytes());
        }
        if let Some(verifier) = &self.second_password {
            put(&mut out, SECOND_PASSWORD, verifier.as_bytes());
        }
        for (replaced, verifier) in &self.earlier {
            put(
                &mut out,
                EARLIER,
                &[&replaced.to_be_bytes()[..], verifier.as_bytes()].concat(),
            );
        }
        match &self.default_roles {
            None => {}
            Some(DefaultRoles::All) => put(&mut out, DEFAULT_ROLE_KIND, &[1]),
            Some(DefaultRoles::None) => put(&mut out, DEFAULT_ROLE_KIND, &[2]),
            Some(DefaultRoles::Named(roles)) => {
                put(&mut out, DEFAULT_ROLE_KIND, &[3]);
                for role in roles {
                    put(&mut out, DEFAULT_ROLE, role.as_bytes());
                }
            }
        }
        for role in &self.administers {
            put(&mut out, ADMINISTERS, role.as_bytes());
        }
        let mut policy = Vec::new();
        self.policy.encode(&mut policy);
        put(&mut out, POLICY, &policy);
        if let Some(profile) = &self.profile {
            put(&mut out, PROFILE, profile.as_bytes());
        }
        out
    }

    fn decode(bytes: &[u8]) -> SqlResult<Self> {
        let [RECORD_VERSION, rest @ ..] = bytes else {
            return Err(damaged());
        };
        let mut rest = rest;
        let mut account = Self::default();
        let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).map_err(|_| damaged());
        while let Some((&tag, after)) = rest.split_first() {
            let (length, after) = after.split_first_chunk::<4>().ok_or_else(damaged)?;
            let (value, after) = after
                .split_at_checked(u32::from_be_bytes(*length) as usize)
                .ok_or_else(damaged)?;
            rest = after;
            let time = || {
                value
                    .try_into()
                    .map(i64::from_be_bytes)
                    .map_err(|_| damaged())
            };
            match tag {
                FLAGS => {
                    let flags = value.first().copied().unwrap_or(0);
                    account.creates_roles = flags & 1 != 0;
                    account.keeps_apart = flags & 2 != 0;
                    account.replicates = flags & 4 != 0;
                    account.locked = flags & 8 != 0;
                    account.must_change = flags & 16 != 0;
                }
                VALID_UNTIL => account.valid_until = Some(time()?),
                PASSWORD_SET => account.password_set = Some(time()?),
                LOCKED_UNTIL => account.locked_until = Some(time()?),
                FAILURES => {
                    account.failures = value
                        .try_into()
                        .map(u32::from_be_bytes)
                        .map_err(|_| damaged())?
                }
                SECOND_PASSWORD => account.second_password = Some(text(value)?),
                EARLIER => {
                    let (replaced, verifier) =
                        value.split_first_chunk::<8>().ok_or_else(damaged)?;
                    account
                        .earlier
                        .push((i64::from_be_bytes(*replaced), text(verifier)?));
                }
                DEFAULT_ROLE_KIND => {
                    account.default_roles = Some(match value {
                        [1] => DefaultRoles::All,
                        [2] => DefaultRoles::None,
                        [3] => DefaultRoles::Named(Vec::new()),
                        _ => return Err(damaged()),
                    });
                }
                DEFAULT_ROLE => match &mut account.default_roles {
                    Some(DefaultRoles::Named(roles)) => roles.push(text(value)?),
                    _ => return Err(damaged()),
                },
                ADMINISTERS => account.administers.push(text(value)?),
                POLICY => account.policy = PasswordPolicy::decode(value).ok_or_else(damaged)?,
                PROFILE => account.profile = Some(text(value)?),
                _ => {}
            }
        }
        Ok(account)
    }

    pub(crate) fn is_locked(&self, now: i64) -> bool {
        self.locked || self.locked_until.is_some_and(|until| until > now)
    }

    /// Whether the password's time is up: it signs in, but only to be changed.
    pub(crate) fn password_expired(&self, policy: &PasswordPolicy, now: i64) -> bool {
        self.must_change || self.expiry(policy).is_some_and(|expiry| expiry <= now)
    }

    /// When the password's time is up.
    pub(crate) fn expiry(&self, policy: &PasswordPolicy) -> Option<i64> {
        let days = policy.lifetime_days.filter(|days| *days > 0)?;
        Some(
            self.password_set?
                .saturating_add(i64::from(days) * DAY_MICROS),
        )
    }

    /// Whether an expired password signs in no more at all.
    fn password_dead(&self, policy: &PasswordPolicy, now: i64) -> bool {
        match (self.expiry(policy), policy.grace_days) {
            (Some(expiry), Some(grace)) => {
                expiry.saturating_add(i64::from(grace) * DAY_MICROS) <= now && grace > 0
            }
            _ => false,
        }
    }
}

/// The account of `role`; the plain one when nothing was ever set for it.
pub(crate) fn of(reader: &dyn KeyValueRead, role: &str) -> SqlResult<RoleAccount> {
    match reader.get(&place(ACCOUNT_SPACE, role))? {
        Some(bytes) => RoleAccount::decode(&bytes),
        None => Ok(RoleAccount::default()),
    }
}

pub(crate) fn every(reader: &dyn KeyValueRead) -> SqlResult<Vec<(String, RoleAccount)>> {
    let start = place(ACCOUNT_SPACE, "");
    let mut found = Vec::new();
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |key, value| {
            let name =
                String::from_utf8_lossy(key.get(start.len()..).unwrap_or_default()).into_owned();
            found.push((name, RoleAccount::decode(value)?));
            Ok(true)
        },
    )?;
    Ok(found)
}

fn store(writer: &mut dyn KeyValueWrite, role: &str, account: &RoleAccount) -> SqlResult<()> {
    if *account == RoleAccount::default() {
        return writer.delete(&place(ACCOUNT_SPACE, role)).map(|_| ());
    }
    writer.put(&place(ACCOUNT_SPACE, role), &account.encode())
}

/// Removes the account of a role that is dropped, and the role from the others'.
pub(super) fn forget(writer: &mut dyn KeyValueWrite, role: &str) -> SqlResult<()> {
    writer.delete(&place(ACCOUNT_SPACE, role))?;
    for (name, mut account) in every(&*writer)? {
        let before = account.clone();
        account.administers.retain(|held| held != role);
        if let Some(DefaultRoles::Named(roles)) = &mut account.default_roles {
            roles.retain(|named| named != role);
        }
        if account != before {
            store(writer, &name, &account)?;
        }
    }
    Ok(())
}

/// The profile `name`, or `None` when it was never made. `default` always is.
pub(crate) fn profile(reader: &dyn KeyValueRead, name: &str) -> SqlResult<Option<PasswordPolicy>> {
    match reader.get(&place(PROFILE_SPACE, name))? {
        Some(bytes) => match bytes.as_slice() {
            [RECORD_VERSION, rest @ ..] => {
                PasswordPolicy::decode(rest).map(Some).ok_or_else(damaged)
            }
            _ => Err(damaged()),
        },
        None => Ok((name == DEFAULT_PROFILE).then(PasswordPolicy::default)),
    }
}

pub(crate) fn every_profile(reader: &dyn KeyValueRead) -> SqlResult<Vec<(String, PasswordPolicy)>> {
    let start = place(PROFILE_SPACE, "");
    let mut names = BTreeSet::from([DEFAULT_PROFILE.to_owned()]);
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |key, _| {
            names.insert(
                String::from_utf8_lossy(key.get(start.len()..).unwrap_or_default()).into_owned(),
            );
            Ok(true)
        },
    )?;
    names
        .into_iter()
        .map(|name| Ok((name.clone(), profile(reader, &name)?.unwrap_or_default())))
        .collect()
}

/// Changes the profile `name`, or makes it when `creating`.
pub(crate) fn change_profile(
    writer: &mut dyn KeyValueWrite,
    name: &str,
    changes: &PasswordPolicy,
    creating: bool,
) -> SqlResult<()> {
    let known = profile(&*writer, name)?;
    let error = |state: SqlState, code: u16, words: &str| {
        SqlError::new(state, format!("profile {} {words}", name.to_uppercase()))
            .with_oracle_code(code)
    };
    let kept = match (known, creating) {
        (Some(_), true) => return Err(error(SqlState::DUPLICATE_OBJECT, 2379, "already exists")),
        (None, false) => return Err(error(SqlState::UNDEFINED_OBJECT, 2380, "does not exist")),
        (kept, _) => kept.unwrap_or_default(),
    };
    let mut record = vec![RECORD_VERSION];
    changes.or(&kept).encode(&mut record);
    writer.put(&place(PROFILE_SPACE, name), &record)
}

pub(crate) fn drop_profile(
    writer: &mut dyn KeyValueWrite,
    name: &str,
    cascade: bool,
) -> SqlResult<()> {
    if profile(&*writer, name)?.is_none() || name == DEFAULT_PROFILE {
        let (code, words) = match name == DEFAULT_PROFILE {
            true => (2381, "cannot be dropped"),
            false => (2380, "does not exist"),
        };
        return Err(SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("profile {} {words}", name.to_uppercase()),
        )
        .with_oracle_code(code));
    }
    for (role, mut account) in every(&*writer)? {
        if account.profile.as_deref() != Some(name) {
            continue;
        }
        if !cascade {
            return Err(SqlError::new(
                SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                format!(
                    "profile {} has users assigned, cannot drop without CASCADE",
                    name.to_uppercase()
                ),
            )
            .with_oracle_code(2382));
        }
        account.profile = None;
        store(writer, &role, &account)?;
    }
    writer.delete(&place(PROFILE_SPACE, name)).map(|_| ())
}

/// The rules that hold for `account`: its own, its profile's and the profile `default`'s.
pub(crate) fn policy_of(
    reader: &dyn KeyValueRead,
    account: &RoleAccount,
) -> SqlResult<PasswordPolicy> {
    let fallback = profile(reader, DEFAULT_PROFILE)?.unwrap_or_default();
    let own = match &account.profile {
        Some(name) => profile(reader, name)?.unwrap_or_default(),
        None => PasswordPolicy::default(),
    };
    Ok(account.policy.or(&own).or(&fallback))
}

/// MySQL's server variables for passwords, each a rule of the profile `default`.
const PASSWORD_VARIABLES: [&str; 9] = [
    "validate_password.length",
    "validate_password.mixed_case_count",
    "validate_password.number_count",
    "validate_password.special_char_count",
    "validate_password.check_user_name",
    "validate_password.policy",
    "password_history",
    "password_reuse_interval",
    "default_password_lifetime",
];

pub(crate) fn is_password_variable(name: &str) -> bool {
    PASSWORD_VARIABLES.contains(&name)
}

/// What the component `validate_password` asks for as it is installed: its `MEDIUM` policy.
pub(crate) const VALIDATED_PASSWORDS: PasswordPolicy = PasswordPolicy {
    least_length: Some(8),
    least_mixed_case: Some(1),
    least_digits: Some(1),
    least_special: Some(1),
    differs_from_name: Some(1),
    windows_rules: None,
    lifetime_days: None,
    grace_days: None,
    reuse_times: None,
    reuse_days: None,
    failed_attempts: None,
    lock_seconds: None,
};

/// The rules that `SET GLOBAL name = value` changes; `None` for a value the variable does not take.
pub(crate) fn rules_of_variable(name: &str, value: &str) -> Option<PasswordPolicy> {
    let mut rules = PasswordPolicy::default();
    let number = || {
        value
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|number| *number != u32::MAX)
    };
    match name {
        "validate_password.length" => rules.least_length = Some(number()?),
        "validate_password.mixed_case_count" => rules.least_mixed_case = Some(number()?),
        "validate_password.number_count" => rules.least_digits = Some(number()?),
        "validate_password.special_char_count" => rules.least_special = Some(number()?),
        "password_history" => rules.reuse_times = Some(number()?),
        "password_reuse_interval" => rules.reuse_days = Some(number()?),
        "default_password_lifetime" => rules.lifetime_days = Some(number()?),
        "validate_password.check_user_name" => {
            rules.differs_from_name = Some(match value.trim().to_ascii_lowercase().as_str() {
                "on" | "1" | "true" => 1,
                "off" | "0" | "false" => 0,
                _ => return None,
            });
        }
        _ => {
            let characters = match value.trim().to_ascii_lowercase().as_str() {
                "low" | "0" => 0,
                "medium" | "1" | "strong" | "2" => 1,
                _ => return None,
            };
            rules.least_mixed_case = Some(characters);
            rules.least_digits = Some(characters);
            rules.least_special = Some(characters);
        }
    }
    Some(rules)
}

/// The password variables and their values, for `SHOW VARIABLES`.
pub(crate) fn variables(reader: &dyn KeyValueRead) -> SqlResult<Vec<(&'static str, String)>> {
    let rules = profile(reader, DEFAULT_PROFILE)?.unwrap_or_default();
    let number = |rule: Option<u32>| rule.unwrap_or(0).to_string();
    let mut found = vec![
        ("default_password_lifetime", number(rules.lifetime_days)),
        ("password_history", number(rules.reuse_times)),
        ("password_reuse_interval", number(rules.reuse_days)),
    ];
    if rules.least_length.is_some() {
        let is_low = [
            rules.least_mixed_case,
            rules.least_digits,
            rules.least_special,
        ]
        .iter()
        .all(|rule| rule.unwrap_or(0) == 0);
        found.extend([
            (
                "validate_password.check_user_name",
                if rules.differs_from_name.unwrap_or(0) > 0 {
                    "ON"
                } else {
                    "OFF"
                }
                .to_owned(),
            ),
            ("validate_password.length", number(rules.least_length)),
            (
                "validate_password.mixed_case_count",
                number(rules.least_mixed_case),
            ),
            ("validate_password.number_count", number(rules.least_digits)),
            (
                "validate_password.policy",
                if is_low { "LOW" } else { "MEDIUM" }.to_owned(),
            ),
            (
                "validate_password.special_char_count",
                number(rules.least_special),
            ),
        ]);
    }
    Ok(found)
}

fn weak(message: impl Into<String>) -> SqlError {
    SqlError::new(SqlState::INVALID_PASSWORD, message)
}

/// Checks a new password that is given in the clear against `policy`.
fn check_strength(policy: &PasswordPolicy, role: &str, password: &str) -> SqlResult<()> {
    let count = |kind: fn(char) -> bool| password.chars().filter(|&c| kind(c)).count();
    let (lower, upper) = (count(char::is_lowercase), count(char::is_uppercase));
    let digits = count(|c| c.is_ascii_digit());
    let special = count(|c| !c.is_alphanumeric());
    let length = password.chars().count();
    let least = |rule: Option<u32>| rule.unwrap_or(0) as usize;
    let mut wrong = Vec::new();
    if length < least(policy.least_length) {
        wrong.push(format!(
            "at least {} characters",
            least(policy.least_length)
        ));
    }
    if lower.min(upper) < least(policy.least_mixed_case) {
        wrong.push(format!(
            "at least {} lower-case and upper-case letters",
            least(policy.least_mixed_case)
        ));
    }
    if digits < least(policy.least_digits) {
        wrong.push(format!("at least {} digits", least(policy.least_digits)));
    }
    if special < least(policy.least_special) {
        wrong.push(format!(
            "at least {} characters that are no letter or digit",
            least(policy.least_special)
        ));
    }
    let lowered = password.to_lowercase();
    let name = role.to_lowercase();
    let reversed: String = name.chars().rev().collect();
    if least(policy.differs_from_name) > 0 && (lowered == name || lowered == reversed) {
        wrong.push("not to be the account's name".to_owned());
    }
    if least(policy.windows_rules) > 0 {
        let kinds = [lower, upper, digits, special]
            .iter()
            .filter(|count| **count > 0)
            .count();
        if length < WINDOWS_LEAST_LENGTH
            || kinds < 3
            || (name.chars().count() > 2 && lowered.contains(&name))
        {
            return Err(weak(
                "Password validation failed. The password does not meet the operating system policy requirements because it is not complex enough.",
            )
            .with_hint("Use eight characters or more of three kinds (upper case, lower case, digits, others), without the login's name.")
            .with_sqlserver_code(15118));
        }
    }
    if wrong.is_empty() {
        return Ok(());
    }
    let error = weak(format!(
        "Your password does not satisfy the current policy requirements: it needs {}",
        wrong.join(", ")
    ));
    Err(match crate::constraints::current_dialect() {
        crate::Dialect::Oracle => error.with_oracle_code(28003),
        _ => error.with_vendor_code(1819),
    })
}

fn is_password(verifier: &str, password: &str) -> bool {
    let prepared = eggdb_text::saslprep(password);
    ScramVerifier::from_stored(verifier)
        .is_some_and(|verifier| verifier.matches_password(prepared.as_bytes()))
}

/// Refuses `password` when it is the present one or an earlier one that may not come back yet.
fn check_reuse(
    policy: &PasswordPolicy,
    account: &RoleAccount,
    present: Option<&str>,
    password: &str,
    now: i64,
) -> SqlResult<()> {
    let times = policy.reuse_times.unwrap_or(0) as usize;
    let days = i64::from(policy.reuse_days.unwrap_or(0));
    if times == 0 && days == 0 {
        return Ok(());
    }
    let too_soon =
        |at: usize, replaced: i64| at < times || replaced.saturating_add(days * DAY_MICROS) > now;
    let used = present.is_some_and(|present| is_password(present, password))
        || account
            .earlier
            .iter()
            .enumerate()
            .any(|(at, (replaced, verifier))| {
                too_soon(at + 1, *replaced) && is_password(verifier, password)
            });
    if !used {
        return Ok(());
    }
    Err(
        weak("Cannot use these credentials because they contradict the password history policy")
            .with_vendor_code(3638),
    )
}

/// Applies what a statement changes of `role`'s account, before the role's own record takes the new
/// password: checks that password, keeps the earlier one, and starts its lifetime.
pub(super) fn apply(
    writer: &mut dyn KeyValueWrite,
    role: &mut StoredRole,
    options: &RoleOptions,
    present: Option<String>,
    is_new: bool,
) -> SqlResult<()> {
    let changes = &options.account;
    let mut account = match is_new {
        true => RoleAccount::default(),
        false => of(&*writer, &role.name)?,
    };
    if let Some(profile_name) = &changes.profile {
        if profile(&*writer, profile_name)?.is_none() {
            return Err(SqlError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("profile {} does not exist", profile_name.to_uppercase()),
            )
            .with_oracle_code(2380));
        }
        account.profile = Some(profile_name.clone()).filter(|name| name != DEFAULT_PROFILE);
    }
    account.policy = changes.policy.or(&account.policy);
    let policy = policy_of(&*writer, &account)?;
    let now = crate::datetime::system_now();
    if let Some(given) = &options.password {
        if let Some(password) = given
            .as_deref()
            .filter(|password| !password.starts_with("SCRAM-SHA-256$"))
        {
            check_strength(&policy, &role.name, password)?;
            check_reuse(&policy, &account, present.as_deref(), password, now)?;
        }
        if let Some(present) = present {
            if changes.keeps_password {
                role.scram_verifier = match given {
                    Some(password) => Some(beside(&present, password)?),
                    None => None,
                };
                account.second_password = Some(present.clone());
            }
            let kept = policy.reuse_times.unwrap_or(0) as usize;
            account.earlier.insert(0, (now, present));
            let days = i64::from(policy.reuse_days.unwrap_or(0)) * DAY_MICROS;
            let mut at = 0;
            account.earlier.retain(|(replaced, _)| {
                at += 1;
                at <= kept.min(MOST_KEPT_PASSWORDS)
                    || (replaced.saturating_add(days) > now && at <= MOST_KEPT_PASSWORDS)
            });
        }
        account.password_set = given.is_some().then_some(now);
        account.must_change = false;
        account.failures = 0;
        account.locked_until = None;
    } else if changes.keeps_password {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "RETAIN CURRENT PASSWORD goes with a new password",
        )
        .with_vendor_code(3895));
    }
    if changes.drops_second || (options.password == Some(None)) {
        account.second_password = None;
    }
    if let Some(creates_roles) = changes.creates_roles {
        account.creates_roles = creates_roles;
    }
    if let Some(inherits) = changes.inherits {
        account.keeps_apart = !inherits;
    }
    if let Some(replicates) = changes.replicates {
        account.replicates = replicates;
    }
    if let Some(valid_until) = changes.valid_until {
        account.valid_until = valid_until;
    }
    if let Some(must_change) = changes.must_change {
        account.must_change = must_change;
    }
    if let Some(locked) = changes.locked {
        account.locked = locked;
        if !locked {
            account.locked_until = None;
            account.failures = 0;
        }
    }
    if let Some(roles) = &changes.default_roles {
        set_default_roles(role, &mut account, roles)?;
    }
    store(writer, &role.name, &account)
}

fn set_default_roles(
    role: &StoredRole,
    account: &mut RoleAccount,
    roles: &DefaultRoles,
) -> SqlResult<()> {
    if let DefaultRoles::Named(named) = roles
        && let Some(other) = named.iter().find(|named| !role.member_of.contains(named))
    {
        return Err(SqlError::new(
            SqlState::INVALID_GRANT_OPERATION,
            format!("`{other}` is not granted to `{}`", role.name),
        )
        .with_vendor_code(3530));
    }
    account.default_roles = Some(roles.clone());
    Ok(())
}

/// The verifier of `password` with the salt and rounds of `present`, so that one sign-in exchange can
/// check either password.
fn beside(present: &str, password: &str) -> SqlResult<String> {
    if password.starts_with("SCRAM-SHA-256$") {
        return Ok(password.to_owned());
    }
    let (rounds, salt, _, _) =
        eggdb_auth::scram::parse_scram_verifier(present).ok_or_else(damaged)?;
    Ok(ScramVerifier::derive(eggdb_text::saslprep(password).as_bytes(), &salt, rounds).to_stored())
}

/// `SET DEFAULT ROLE ... TO user`.
pub(crate) fn change_default_roles(
    writer: &mut dyn KeyValueWrite,
    users: &[String],
    roles: &DefaultRoles,
) -> SqlResult<()> {
    for user in users {
        let role = stored_role(&*writer, user)?.ok_or_else(|| super::missing_role(user))?;
        let mut account = of(&*writer, user)?;
        set_default_roles(&role, &mut account, roles)?;
        store(writer, user, &account)?;
    }
    Ok(())
}

/// Lets `member` grant `role` to others, or no longer.
pub(super) fn set_administers(
    writer: &mut dyn KeyValueWrite,
    member: &str,
    role: &str,
    wanted: bool,
) -> SqlResult<()> {
    let mut account = of(&*writer, member)?;
    account.administers.retain(|held| held != role);
    if wanted {
        account.administers.push(role.to_owned());
    }
    store(writer, member, &account)
}

/// The verifier a sign-in as `role` is checked against, both passwords in one when two are good;
/// `None` when the account may not sign in now.
pub(super) fn sign_in_verifier(
    reader: &dyn KeyValueRead,
    role: &StoredRole,
) -> SqlResult<Option<String>> {
    let Some(verifier) = &role.scram_verifier else {
        return Ok(None);
    };
    let account = of(reader, &role.name)?;
    let now = crate::datetime::system_now();
    let policy = policy_of(reader, &account)?;
    if account.is_locked(now)
        || account.valid_until.is_some_and(|until| until <= now)
        || account.password_dead(&policy, now)
    {
        return Ok(None);
    }
    Ok(Some(match &account.second_password {
        Some(second) => {
            eggdb_auth::scram::both_verifiers(verifier, second).unwrap_or_else(|| verifier.clone())
        }
        None => verifier.clone(),
    }))
}

/// Records that `user` signed in or failed to, when a policy locks accounts after failures.
pub fn note_sign_in<S: KeyValueStore>(database: &S, user: &str, succeeded: bool) {
    let _ = noted(database, user, succeeded);
}

fn noted<S: KeyValueStore>(database: &S, user: &str, succeeded: bool) -> SqlResult<()> {
    let change = |reader: &dyn KeyValueRead| -> SqlResult<Option<RoleAccount>> {
        if stored_role(reader, user)?.is_none() {
            return Ok(None);
        }
        let mut account = of(reader, user)?;
        let before = account.clone();
        let now = crate::datetime::system_now();
        if succeeded {
            account.failures = 0;
            account.locked_until = None;
        } else {
            let policy = policy_of(reader, &account)?;
            let Some(most) = policy.failed_attempts.filter(|most| *most > 0) else {
                return Ok(None);
            };
            if account.is_locked(now) {
                return Ok(None);
            }
            if account.locked_until.take().is_some() {
                account.failures = 0;
            }
            account.failures = account.failures.saturating_add(1);
            if account.failures >= most {
                account.locked_until = Some(match policy.lock_seconds.unwrap_or(0) {
                    0 => UNTIL_UNLOCKED,
                    seconds => now.saturating_add(i64::from(seconds) * SECOND_MICROS),
                });
            }
        }
        Ok((account != before).then_some(account))
    };
    if change(&database.begin_read()?)?.is_none() {
        return Ok(());
    }
    let mut writer = database.begin_write()?;
    if let Some(account) = change(&writer)? {
        store(&mut writer, user, &account)?;
        return writer.commit();
    }
    writer.rollback()
}

/// The roles a session has made active, for the statement that runs now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveRoles {
    pub(crate) user: String,
    pub(crate) roles: Arc<BTreeSet<String>>,
}

thread_local! {
    static ACTIVE: RefCell<Option<ActiveRoles>> = const { RefCell::new(None) };
}

pub(crate) struct EnteredRoles(Option<ActiveRoles>);

impl Drop for EnteredRoles {
    fn drop(&mut self) {
        ACTIVE.set(self.0.take());
    }
}

pub(crate) fn enter_active(roles: Option<ActiveRoles>) -> EnteredRoles {
    EnteredRoles(ACTIVE.replace(roles))
}

/// Whether the rights of `parent`, which `member` is a member of, are held without `SET ROLE`.
pub(super) fn inherits(reader: &dyn KeyValueRead, member: &str, parent: &str) -> SqlResult<bool> {
    let chosen = ACTIVE.with_borrow(|active| {
        active
            .as_ref()
            .filter(|active| active.user == member)
            .map(|active| active.roles.contains(parent))
    });
    match chosen {
        Some(active) => Ok(active),
        None => Ok(!of(reader, member)?.keeps_apart),
    }
}

/// The roles active in the statement's session, for `CURRENT_ROLE()`.
pub(crate) fn active_roles() -> Option<Arc<BTreeSet<String>>> {
    ACTIVE.with_borrow(|active| active.as_ref().map(|active| Arc::clone(&active.roles)))
}

/// The roles of `role` that are active when it signs in; `None` when all it inherits are.
pub(crate) fn active_at_sign_in(
    reader: &dyn KeyValueRead,
    role: &StoredRole,
) -> SqlResult<Option<ActiveRoles>> {
    let named = match of(reader, &role.name)?.default_roles {
        None | Some(DefaultRoles::All) => return Ok(None),
        Some(DefaultRoles::None) => Vec::new(),
        Some(DefaultRoles::Named(roles)) => roles,
    };
    Ok(Some(ActiveRoles {
        user: role.name.clone(),
        roles: Arc::new(
            named
                .into_iter()
                .filter(|name| role.member_of.contains(name))
                .collect(),
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_round_trip_and_damaged_ones_are_errors() {
        let account = RoleAccount {
            creates_roles: true,
            keeps_apart: true,
            must_change: true,
            valid_until: Some(-5),
            password_set: Some(9),
            failures: 3,
            locked_until: Some(UNTIL_UNLOCKED),
            second_password: Some("SCRAM".into()),
            earlier: vec![(1, "a".into()), (2, "b".into())],
            default_roles: Some(DefaultRoles::Named(vec!["reader".into()])),
            administers: vec!["writer".into()],
            policy: PasswordPolicy {
                least_length: Some(12),
                lock_seconds: Some(0),
                ..PasswordPolicy::default()
            },
            profile: Some("strict".into()),
            ..RoleAccount::default()
        };
        let bytes = account.encode();
        assert_eq!(RoleAccount::decode(&bytes).unwrap(), account);
        for cut in 1..bytes.len() {
            let _ = RoleAccount::decode(&bytes[..cut]);
        }
        assert!(RoleAccount::decode(&[2]).is_err());
        assert!(RoleAccount::decode(&[1, POLICY, 0, 0, 0, 1, 7]).is_err());
    }

    #[test]
    fn passwords_are_checked_by_every_rule() {
        let policy = PasswordPolicy {
            least_length: Some(8),
            least_mixed_case: Some(1),
            least_digits: Some(1),
            least_special: Some(1),
            differs_from_name: Some(1),
            ..PasswordPolicy::default()
        };
        assert!(check_strength(&policy, "ada", "Tr0ub4dor&3").is_ok());
        for weak in ["Tr0&3", "tr0ub4dor&3", "Troubador&x", "Tr0ub4dor33"] {
            assert!(check_strength(&policy, "ada", weak).is_err(), "{weak}");
        }
        let windows = PasswordPolicy {
            windows_rules: Some(1),
            ..PasswordPolicy::default()
        };
        assert!(check_strength(&windows, "ada", "correct Horse").is_ok());
        assert!(check_strength(&windows, "ada", "Lovelace-ada-1").is_err());
        assert!(check_strength(&windows, "ada", "onlylowercase").is_err());
    }

    #[test]
    fn rules_fall_back_to_the_profile() {
        let own = PasswordPolicy {
            lifetime_days: Some(0),
            ..PasswordPolicy::default()
        };
        let profile = PasswordPolicy {
            lifetime_days: Some(90),
            failed_attempts: Some(5),
            ..PasswordPolicy::default()
        };
        let both = own.or(&profile);
        assert_eq!(
            (both.lifetime_days, both.failed_attempts),
            (Some(0), Some(5))
        );
        let account = RoleAccount {
            password_set: Some(0),
            ..RoleAccount::default()
        };
        assert!(!account.password_expired(&both, i64::MAX));
        assert!(account.password_expired(&profile, 90 * DAY_MICROS));
        assert!(!account.password_expired(&profile, 89 * DAY_MICROS));
    }
}
