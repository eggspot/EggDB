//! Keys a PKCS#11 token derives (OASIS PKCS #11 v2.40): an HSM, a smart card or a software token
//! computes the key from a secret that never leaves it.

use crate::dynamic_library::DynamicLibrary;
use std::ffi::{c_ulong, c_void};
use std::path::PathBuf;
use std::ptr;

type Word = c_ulong;
type Address = *mut c_void;

const FUNCTIONS: usize = 44;
const INITIALIZE: usize = 0;
const FINALIZE: usize = 1;
const GET_SLOT_LIST: usize = 4;
const GET_TOKEN_INFO: usize = 6;
const OPEN_SESSION: usize = 12;
const CLOSE_SESSION: usize = 13;
const LOGIN: usize = 18;
const GET_ATTRIBUTE_VALUE: usize = 24;
const FIND_OBJECTS_INIT: usize = 26;
const FIND_OBJECTS: usize = 27;
const FIND_OBJECTS_FINAL: usize = 28;
const SIGN_INIT: usize = 42;
const SIGN: usize = 43;

const OK: Word = 0;
const ALREADY_INITIALIZED: Word = 0x191;
const ALREADY_SIGNED_IN: Word = 0x100;
const SERIAL_SESSION: Word = 4;
const USER: Word = 1;
const SECRET_KEY: Word = 4;
const CLASS: Word = 0;
const LABEL: Word = 3;
const KEY_TYPE: Word = 0x100;
const ID: Word = 0x102;
const GENERIC_SECRET: Word = 0x10;
const AES: Word = 0x1F;
const SHA256_HMAC_KEY: Word = 0x2B;
const SHA256_HMAC: Word = 0x251;
const AES_CMAC: Word = 0x108A;

const MOST_SLOTS: usize = 1024;
const KEY_BYTES: usize = 32;
const PURPOSE: &[u8] = b"EggDB database key";
const TOKEN_LABEL_BYTES: usize = 32;
const TOKEN_SERIAL_AT: usize = 80;
const TOKEN_SERIAL_BYTES: usize = 16;

#[cfg_attr(windows, repr(C, packed))]
#[cfg_attr(not(windows), repr(C))]
struct FunctionList {
    version: [u8; 2],
    functions: [*const c_void; FUNCTIONS],
}

#[cfg_attr(windows, repr(C, packed))]
#[cfg_attr(not(windows), repr(C))]
struct Attribute {
    kind: Word,
    value: *const c_void,
    length: Word,
}

#[cfg_attr(windows, repr(C, packed))]
#[cfg_attr(not(windows), repr(C))]
struct Mechanism {
    kind: Word,
    parameter: *const c_void,
    parameter_length: Word,
}

#[repr(C, align(8))]
struct TokenInfo([u8; 512]);

type GetFunctionList = unsafe extern "C" fn(*mut *const FunctionList) -> Word;
type TakesAddress = unsafe extern "C" fn(Address) -> Word;
type GetSlotList = unsafe extern "C" fn(u8, *mut Word, *mut Word) -> Word;
type GetTokenInfo = unsafe extern "C" fn(Word, *mut TokenInfo) -> Word;
type OpenSession = unsafe extern "C" fn(Word, Word, Address, Address, *mut Word) -> Word;
type TakesSession = unsafe extern "C" fn(Word) -> Word;
type Login = unsafe extern "C" fn(Word, Word, *const u8, Word) -> Word;
type GetAttributeValue = unsafe extern "C" fn(Word, Word, *mut Attribute, Word) -> Word;
type FindObjectsInit = unsafe extern "C" fn(Word, *const Attribute, Word) -> Word;
type FindObjects = unsafe extern "C" fn(Word, *mut Word, Word, *mut Word) -> Word;
type SignInit = unsafe extern "C" fn(Word, *const Mechanism, Word) -> Word;
type Sign = unsafe extern "C" fn(Word, *const u8, Word, *mut u8, *mut Word) -> Word;

/// A secret key on a PKCS#11 token, and how to reach it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct TokenKey {
    /// The vendor's PKCS#11 module, a shared library.
    pub module: PathBuf,
    /// The token's label, when only one token may be used.
    pub token_label: Option<String>,
    /// The token's serial number, when only one token may be used.
    pub serial: Option<String>,
    /// The key's label (`CKA_LABEL`).
    pub object_label: Option<String>,
    /// The key's identifier (`CKA_ID`).
    pub object_id: Option<Vec<u8>>,
    /// The PIN of the token's user, when the token asks for one.
    pub pin: Option<Vec<u8>>,
    /// What tells this key from others derived from the same secret.
    pub context: Vec<u8>,
}

impl std::fmt::Debug for TokenKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenKey")
            .field("module", &self.module)
            .field("token_label", &self.token_label)
            .field("object_label", &self.object_label)
            .finish_non_exhaustive()
    }
}

impl TokenKey {
    /// The 32-byte key the token derives from its secret: the key derivation in counter mode of
    /// NIST SP 800-108, with HMAC-SHA-256 for a generic secret and AES-CMAC for an AES key. The
    /// same secret and context always give the same key.
    ///
    /// # Errors
    /// What is missing or what the token refused.
    pub fn derive(&self) -> Result<[u8; KEY_BYTES], String> {
        // SAFETY: the operator named this module to run in the program, as PKCS#11 modules do.
        let library = unsafe { DynamicLibrary::open(&self.module) }
            .map_err(|error| format!("cannot load {}: {error}", self.module.display()))?;
        let address = library
            .symbol(c"C_GetFunctionList")
            .ok_or_else(|| format!("{} is not a PKCS#11 module", self.module.display()))?;
        // SAFETY: a PKCS#11 module exports `C_GetFunctionList` with this signature.
        let get_function_list = unsafe { std::mem::transmute::<Address, GetFunctionList>(address) };
        let mut list: *const FunctionList = ptr::null();
        // SAFETY: `list` is a valid place for the address the module gives.
        accepted("C_GetFunctionList", unsafe {
            get_function_list(&raw mut list)
        })?;
        let module = Module::of(list)?;
        self.derive_with(&module)
    }

    fn derive_with(&self, module: &Module) -> Result<[u8; KEY_BYTES], String> {
        let _running = module.initialize()?;
        let slot = self.slot(module)?;
        let session = module.open_session(slot)?;
        if let Some(pin) = &self.pin {
            session.sign_in(pin)?;
        }
        let key = session.find_key(self)?;
        match session.key_type(key)? {
            GENERIC_SECRET | SHA256_HMAC_KEY => {
                let mac = session.mac(SHA256_HMAC, key, &self.derivation_input(1))?;
                mac.get(..KEY_BYTES)
                    .and_then(|mac| mac.try_into().ok())
                    .ok_or_else(|| "the token's HMAC-SHA-256 is too short".to_owned())
            }
            AES => {
                let mut derived = [0u8; KEY_BYTES];
                for (counter, half) in (1u32..).zip(derived.chunks_exact_mut(KEY_BYTES / 2)) {
                    let mac = session.mac(AES_CMAC, key, &self.derivation_input(counter))?;
                    let mac = mac
                        .get(..half.len())
                        .ok_or_else(|| "the token's AES-CMAC is too short".to_owned())?;
                    half.copy_from_slice(mac);
                }
                Ok(derived)
            }
            other => Err(format!(
                "the key's type 0x{other:x} is not a generic secret, an HMAC-SHA-256 key or an AES key"
            )),
        }
    }

    fn derivation_input(&self, counter: u32) -> Vec<u8> {
        let mut input = counter.to_be_bytes().to_vec();
        input.extend_from_slice(PURPOSE);
        input.push(0);
        input.extend_from_slice(&self.context);
        input.extend_from_slice(&(8 * KEY_BYTES as u32).to_be_bytes());
        input
    }

    fn slot(&self, module: &Module) -> Result<Word, String> {
        let mut found = Vec::new();
        for slot in module.slots()? {
            let info = module.token_info(slot)?;
            let label = padded_text(&info.0[..TOKEN_LABEL_BYTES]);
            let serial =
                padded_text(&info.0[TOKEN_SERIAL_AT..TOKEN_SERIAL_AT + TOKEN_SERIAL_BYTES]);
            let wanted = self
                .token_label
                .as_ref()
                .is_none_or(|wanted| *wanted == label)
                && self.serial.as_ref().is_none_or(|wanted| *wanted == serial);
            if wanted {
                found.push(slot);
            }
        }
        match found[..] {
            [slot] => Ok(slot),
            [] => Err("no token with that label and serial number is present".to_owned()),
            _ => Err("more than one token is present: name one with token= or serial=".to_owned()),
        }
    }
}

fn padded_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_end_matches([' ', '\0'])
        .to_owned()
}

fn accepted(function: &str, status: Word) -> Result<(), String> {
    match status {
        OK => Ok(()),
        0x30 => Err(format!("{function}: the device reports an error")),
        0x60 => Err(format!("{function}: the key handle is not valid")),
        0x68 => Err(format!(
            "{function}: the key may not sign (CKA_SIGN is false)"
        )),
        0x70 => Err(format!("{function}: the token does not have the mechanism")),
        0xA0 => Err(format!("{function}: the PIN is wrong")),
        0xA4 => Err(format!("{function}: the PIN is locked")),
        0xE0 => Err(format!("{function}: the token is not present")),
        0x101 => Err(format!("{function}: the token asks for a PIN")),
        status => Err(format!("{function}: the module answered 0x{status:x}")),
    }
}

struct Module {
    functions: [*const c_void; FUNCTIONS],
}

struct Running<'m> {
    module: &'m Module,
    ours: bool,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if !self.ours {
            return;
        }
        if let Ok(finalize) = self.module.function(FINALIZE) {
            // SAFETY: the module put `C_Finalize` at this place of its list.
            let finalize = unsafe { std::mem::transmute::<*const c_void, TakesAddress>(finalize) };
            // SAFETY: the module was initialized here, and its argument is reserved as NULL.
            unsafe { finalize(ptr::null_mut()) };
        }
    }
}

impl Module {
    fn of(list: *const FunctionList) -> Result<Self, String> {
        if list.is_null() {
            return Err("the module gave no function list".to_owned());
        }
        // SAFETY: the module gave a list of version 2, which holds at least these functions; the
        // packed layout is read without assuming alignment.
        let list = unsafe { list.read_unaligned() };
        let version = list.version;
        if version[0] < 2 {
            return Err(format!(
                "the module speaks PKCS#11 {}.{}, before 2.0",
                version[0], version[1]
            ));
        }
        Ok(Self {
            functions: list.functions,
        })
    }

    fn function(&self, index: usize) -> Result<*const c_void, String> {
        self.functions
            .get(index)
            .copied()
            .filter(|address| !address.is_null())
            .ok_or_else(|| "the module's function list has a gap".to_owned())
    }

    fn initialize(&self) -> Result<Running<'_>, String> {
        // SAFETY: the module put `C_Initialize` at this place of its list.
        let initialize = unsafe {
            std::mem::transmute::<*const c_void, TakesAddress>(self.function(INITIALIZE)?)
        };
        // SAFETY: NULL arguments ask for no callbacks and no locking.
        let status = unsafe { initialize(ptr::null_mut()) };
        if status != ALREADY_INITIALIZED {
            accepted("C_Initialize", status)?;
        }
        Ok(Running {
            module: self,
            ours: status == OK,
        })
    }

    fn slots(&self) -> Result<Vec<Word>, String> {
        // SAFETY: the module put `C_GetSlotList` at this place of its list.
        let get_slot_list = unsafe {
            std::mem::transmute::<*const c_void, GetSlotList>(self.function(GET_SLOT_LIST)?)
        };
        let mut slots: Vec<Word> = vec![0; MOST_SLOTS];
        let mut count = MOST_SLOTS as Word;
        // SAFETY: `slots` has room for `count` slots, which the module must not pass.
        accepted("C_GetSlotList", unsafe {
            get_slot_list(1, slots.as_mut_ptr(), &raw mut count)
        })?;
        slots.truncate(usize::try_from(count).unwrap_or(0));
        Ok(slots)
    }

    fn token_info(&self, slot: Word) -> Result<TokenInfo, String> {
        // SAFETY: the module put `C_GetTokenInfo` at this place of its list.
        let get_token_info = unsafe {
            std::mem::transmute::<*const c_void, GetTokenInfo>(self.function(GET_TOKEN_INFO)?)
        };
        let mut info = TokenInfo([0; 512]);
        // SAFETY: `info` is larger than the structure the module fills on any system.
        accepted("C_GetTokenInfo", unsafe {
            get_token_info(slot, &raw mut info)
        })?;
        Ok(info)
    }

    fn open_session(&self, slot: Word) -> Result<TokenSession<'_>, String> {
        // SAFETY: the module put `C_OpenSession` at this place of its list.
        let open = unsafe {
            std::mem::transmute::<*const c_void, OpenSession>(self.function(OPEN_SESSION)?)
        };
        let mut handle: Word = 0;
        // SAFETY: `handle` is a valid place for the session, and no callback is given.
        let status = unsafe {
            open(
                slot,
                SERIAL_SESSION,
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut handle,
            )
        };
        accepted("C_OpenSession", status)?;
        Ok(TokenSession {
            module: self,
            handle,
        })
    }
}

struct TokenSession<'m> {
    module: &'m Module,
    handle: Word,
}

impl Drop for TokenSession<'_> {
    fn drop(&mut self) {
        if let Ok(close) = self.module.function(CLOSE_SESSION) {
            // SAFETY: the module put `C_CloseSession` at this place of its list.
            let close = unsafe { std::mem::transmute::<*const c_void, TakesSession>(close) };
            // SAFETY: the session is open and closed once.
            unsafe { close(self.handle) };
        }
    }
}

impl TokenSession<'_> {
    fn sign_in(&self, pin: &[u8]) -> Result<(), String> {
        // SAFETY: the module put `C_Login` at this place of its list.
        let login =
            unsafe { std::mem::transmute::<*const c_void, Login>(self.module.function(LOGIN)?) };
        // SAFETY: the PIN's address and length are those of `pin`.
        let status = unsafe { login(self.handle, USER, pin.as_ptr(), pin.len() as Word) };
        match status {
            ALREADY_SIGNED_IN => Ok(()),
            status => accepted("C_Login", status),
        }
    }

    fn find_key(&self, wanted: &TokenKey) -> Result<Word, String> {
        let class = SECRET_KEY;
        let mut template = vec![Attribute {
            kind: CLASS,
            value: (&raw const class).cast(),
            length: size_of::<Word>() as Word,
        }];
        let label = wanted
            .object_label
            .as_ref()
            .map(|label| (LABEL, label.as_bytes()));
        let id = wanted.object_id.as_ref().map(|id| (ID, id.as_slice()));
        for (kind, bytes) in label.into_iter().chain(id) {
            template.push(Attribute {
                kind,
                value: bytes.as_ptr().cast(),
                length: bytes.len() as Word,
            });
        }
        // SAFETY: the module put `C_FindObjectsInit` at this place of its list.
        let start = unsafe {
            std::mem::transmute::<*const c_void, FindObjectsInit>(
                self.module.function(FIND_OBJECTS_INIT)?,
            )
        };
        // SAFETY: the module put `C_FindObjects` at this place of its list.
        let find = unsafe {
            std::mem::transmute::<*const c_void, FindObjects>(self.module.function(FIND_OBJECTS)?)
        };
        // SAFETY: the module put `C_FindObjectsFinal` at this place of its list.
        let finish = unsafe {
            std::mem::transmute::<*const c_void, TakesSession>(
                self.module.function(FIND_OBJECTS_FINAL)?,
            )
        };
        // SAFETY: the template's attributes point at values that outlive the call.
        let status = unsafe { start(self.handle, template.as_ptr(), template.len() as Word) };
        accepted("C_FindObjectsInit", status)?;
        let mut keys: [Word; 2] = [0; 2];
        let mut count: Word = 0;
        // SAFETY: `keys` has room for the two objects asked for.
        let status = unsafe { find(self.handle, keys.as_mut_ptr(), 2, &raw mut count) };
        // SAFETY: the search was started above and ends here.
        unsafe { finish(self.handle) };
        accepted("C_FindObjects", status)?;
        match count {
            1 => Ok(keys[0]),
            0 => {
                Err("the token holds no such secret key (a PIN may be needed to see it)".to_owned())
            }
            _ => Err("more than one secret key fits: name it by id= too".to_owned()),
        }
    }

    fn key_type(&self, key: Word) -> Result<Word, String> {
        // SAFETY: the module put `C_GetAttributeValue` at this place of its list.
        let get = unsafe {
            std::mem::transmute::<*const c_void, GetAttributeValue>(
                self.module.function(GET_ATTRIBUTE_VALUE)?,
            )
        };
        let mut kind: Word = Word::MAX;
        let mut attribute = Attribute {
            kind: KEY_TYPE,
            value: (&raw mut kind).cast_const().cast(),
            length: size_of::<Word>() as Word,
        };
        // SAFETY: the attribute's value is a place of the length it says.
        accepted("C_GetAttributeValue", unsafe {
            get(self.handle, key, &raw mut attribute, 1)
        })?;
        // SAFETY: the module wrote the key's type to `kind`, which its address was given for.
        Ok(unsafe { (&raw const kind).read_volatile() })
    }

    fn mac(&self, mechanism: Word, key: Word, input: &[u8]) -> Result<Vec<u8>, String> {
        // SAFETY: the module put `C_SignInit` at this place of its list.
        let start = unsafe {
            std::mem::transmute::<*const c_void, SignInit>(self.module.function(SIGN_INIT)?)
        };
        // SAFETY: the module put `C_Sign` at this place of its list.
        let sign =
            unsafe { std::mem::transmute::<*const c_void, Sign>(self.module.function(SIGN)?) };
        let mechanism = Mechanism {
            kind: mechanism,
            parameter: ptr::null(),
            parameter_length: 0,
        };
        // SAFETY: the mechanism takes no parameter and outlives the call.
        accepted("C_SignInit", unsafe {
            start(self.handle, &raw const mechanism, key)
        })?;
        let mut mac = vec![0u8; 64];
        let mut length = mac.len() as Word;
        // SAFETY: the input's address and length are its own, and `mac` has room for `length` bytes.
        let status = unsafe {
            sign(
                self.handle,
                input.as_ptr(),
                input.len() as Word,
                mac.as_mut_ptr(),
                &raw mut length,
            )
        };
        accepted("C_Sign", status)?;
        mac.truncate(usize::try_from(length).unwrap_or(0));
        Ok(mac)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn accept_address(_: Address) -> Word {
        OK
    }

    unsafe extern "C" fn accept_session(_: Word) -> Word {
        OK
    }

    unsafe extern "C" fn one_slot(_: u8, slots: *mut Word, count: *mut Word) -> Word {
        // SAFETY: the caller gives room for at least one slot.
        unsafe { slots.write(9) };
        // SAFETY: the caller gives a valid count.
        unsafe { count.write(1) };
        OK
    }

    unsafe extern "C" fn labelled_token(slot: Word, info: *mut TokenInfo) -> Word {
        assert_eq!(slot, 9);
        let mut filled = TokenInfo([b' '; 512]);
        filled.0[..4].copy_from_slice(b"prod");
        filled.0[TOKEN_SERIAL_AT..TOKEN_SERIAL_AT + 3].copy_from_slice(b"77A");
        // SAFETY: the caller gives a valid place.
        unsafe { info.write(filled) };
        OK
    }

    unsafe extern "C" fn open(
        _: Word,
        _: Word,
        _: Address,
        _: Address,
        session: *mut Word,
    ) -> Word {
        // SAFETY: the caller gives a valid place.
        unsafe { session.write(5) };
        OK
    }

    unsafe extern "C" fn login(_: Word, _: Word, pin: *const u8, length: Word) -> Word {
        // SAFETY: the caller gives the PIN's address and length.
        let pin = unsafe { std::slice::from_raw_parts(pin, length as usize) };
        if pin == b"1234" { OK } else { 0xA0 }
    }

    unsafe extern "C" fn aes_key(_: Word, _: Word, attribute: *mut Attribute, _: Word) -> Word {
        // SAFETY: the caller gives one attribute.
        let attribute = unsafe { attribute.read_unaligned() };
        // SAFETY: the attribute's value is a place for a word.
        unsafe {
            attribute
                .value
                .cast_mut()
                .cast::<Word>()
                .write_unaligned(AES)
        };
        OK
    }

    unsafe extern "C" fn start_search(_: Word, template: *const Attribute, count: Word) -> Word {
        assert_eq!(count, 2);
        // SAFETY: the caller gives two attributes.
        let label = unsafe { template.add(1).read_unaligned() };
        let (kind, length) = (label.kind, label.length);
        assert_eq!((kind, length), (LABEL, 5));
        OK
    }

    unsafe extern "C" fn one_object(
        _: Word,
        objects: *mut Word,
        _: Word,
        count: *mut Word,
    ) -> Word {
        // SAFETY: the caller gives room for at least one object.
        unsafe { objects.write(3) };
        // SAFETY: the caller gives a valid count.
        unsafe { count.write(1) };
        OK
    }

    unsafe extern "C" fn start_mac(_: Word, mechanism: *const Mechanism, key: Word) -> Word {
        // SAFETY: the caller gives a mechanism.
        let kind = unsafe { mechanism.read_unaligned() }.kind;
        assert_eq!((kind, key), (AES_CMAC, 3));
        OK
    }

    unsafe extern "C" fn mac_of_counter(
        _: Word,
        input: *const u8,
        length: Word,
        mac: *mut u8,
        room: *mut Word,
    ) -> Word {
        // SAFETY: the caller gives the input's address and length.
        let input = unsafe { std::slice::from_raw_parts(input, length as usize) };
        assert!(input[4..].starts_with(PURPOSE));
        // SAFETY: the caller gives room for 64 bytes.
        unsafe { mac.write_bytes(input[3], 16) };
        // SAFETY: the caller gives a valid length.
        unsafe { room.write(16) };
        OK
    }

    fn software_token() -> Module {
        let mut functions = [ptr::null::<c_void>(); FUNCTIONS];
        functions[INITIALIZE] = accept_address as *const c_void;
        functions[FINALIZE] = accept_address as *const c_void;
        functions[GET_SLOT_LIST] = one_slot as *const c_void;
        functions[GET_TOKEN_INFO] = labelled_token as *const c_void;
        functions[OPEN_SESSION] = open as *const c_void;
        functions[CLOSE_SESSION] = accept_session as *const c_void;
        functions[LOGIN] = login as *const c_void;
        functions[GET_ATTRIBUTE_VALUE] = aes_key as *const c_void;
        functions[FIND_OBJECTS_INIT] = start_search as *const c_void;
        functions[FIND_OBJECTS] = one_object as *const c_void;
        functions[FIND_OBJECTS_FINAL] = accept_session as *const c_void;
        functions[SIGN_INIT] = start_mac as *const c_void;
        functions[SIGN] = mac_of_counter as *const c_void;
        let list = FunctionList {
            version: [2, 40],
            functions,
        };
        Module::of(&raw const list).unwrap()
    }

    fn wanted() -> TokenKey {
        TokenKey {
            token_label: Some("prod".to_owned()),
            object_label: Some("eggdb".to_owned()),
            pin: Some(b"1234".to_vec()),
            ..TokenKey::default()
        }
    }

    #[test]
    fn an_aes_key_on_a_token_derives_both_halves_of_the_database_key() {
        let key = wanted().derive_with(&software_token()).unwrap();
        assert_eq!(key[..16], [1u8; 16]);
        assert_eq!(key[16..], [2u8; 16]);
    }

    #[test]
    fn a_wrong_pin_and_an_absent_token_are_said() {
        let module = software_token();
        let wrong_pin = TokenKey {
            pin: Some(b"0000".to_vec()),
            ..wanted()
        };
        assert!(
            wrong_pin
                .derive_with(&module)
                .unwrap_err()
                .contains("PIN is wrong")
        );
        let elsewhere = TokenKey {
            serial: Some("78".to_owned()),
            ..wanted()
        };
        assert!(
            elsewhere
                .derive_with(&module)
                .unwrap_err()
                .contains("no token")
        );
    }

    #[test]
    fn a_context_gives_another_key() {
        let renewed = TokenKey {
            context: b"2027".to_vec(),
            ..wanted()
        };
        assert_ne!(renewed.derivation_input(1), wanted().derivation_input(1));
    }
}
