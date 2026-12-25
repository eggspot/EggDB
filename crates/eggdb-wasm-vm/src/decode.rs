use crate::run::BlockTargets;
use std::sync::{Arc, OnceLock};

/// Why a module was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WasmError {
    /// The bytes are not a valid WebAssembly binary.
    Malformed(&'static str),
    /// The module uses a feature this interpreter does not run yet.
    Unsupported(&'static str),
}

impl std::fmt::Display for WasmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WasmError::Malformed(what) => write!(f, "the WebAssembly module is malformed: {what}"),
            WasmError::Unsupported(what) => write!(
                f,
                "the WebAssembly module uses {what}, which is not supported yet"
            ),
        }
    }
}

impl std::error::Error for WasmError {}

const MAX_ITEMS: u32 = 100_000;
pub(crate) const I32: u8 = 0x7f;
pub(crate) const I64: u8 = 0x7e;
pub(crate) const F32: u8 = 0x7d;
pub(crate) const F64: u8 = 0x7c;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FuncType {
    pub(crate) params: Vec<u8>,
    pub(crate) results: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Function {
    pub(crate) type_index: u32,
    pub(crate) locals: Vec<u8>,
    pub(crate) code: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Import {
    pub(crate) module: String,
    pub(crate) name: String,
    pub(crate) type_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Global {
    pub(crate) value_type: u8,
    pub(crate) mutable: bool,
    pub(crate) init: u64,
}

/// A parsed WebAssembly module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
    pub(crate) types: Vec<FuncType>,
    pub(crate) imports: Vec<Import>,
    pub(crate) functions: Vec<Function>,
    pub(crate) memory: Option<(u32, Option<u32>)>,
    pub(crate) globals: Vec<Global>,
    pub(crate) exports: Vec<(String, u32)>,
    pub(crate) data: Vec<(u32, Vec<u8>)>,
    pub(crate) table: Option<(u32, Option<u32>)>,
    pub(crate) elements: Vec<(u32, Vec<u32>)>,
    pub(crate) start: Option<u32>,
    pub(crate) custom: Vec<(String, Vec<u8>)>,
    pub(crate) targets: OnceLock<Arc<BlockTargets>>,
    pub(crate) native: crate::native::NativeCode,
}

const KEPT_CUSTOM_PREFIX: &str = "eggdb.";

const MOST_TABLE_ELEMENTS: u32 = 1_000_000;

pub(crate) struct Reader<'b> {
    pub(crate) bytes: &'b [u8],
    pub(crate) at: usize,
}

impl<'b> Reader<'b> {
    pub(crate) fn byte(&mut self) -> Result<u8, WasmError> {
        let byte = *self
            .bytes
            .get(self.at)
            .ok_or(WasmError::Malformed("unexpected end"))?;
        self.at += 1;
        Ok(byte)
    }

    pub(crate) fn take(&mut self, count: usize) -> Result<&'b [u8], WasmError> {
        let end = self
            .at
            .checked_add(count)
            .filter(|end| *end <= self.bytes.len())
            .ok_or(WasmError::Malformed("unexpected end"))?;
        let taken = &self.bytes[self.at..end];
        self.at = end;
        Ok(taken)
    }

    pub(crate) fn unsigned(&mut self, bits: u32) -> Result<u64, WasmError> {
        let mut value = 0u64;
        let mut shift = 0;
        loop {
            let byte = self.byte()?;
            if shift >= bits.div_ceil(7) * 7 {
                return Err(WasmError::Malformed("an integer is too long"));
            }
            value |= u64::from(byte & 0x7f) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                if bits < 64 && value >> bits != 0 {
                    return Err(WasmError::Malformed("an integer is out of range"));
                }
                return Ok(value);
            }
        }
    }

    pub(crate) fn signed(&mut self, bits: u32) -> Result<i64, WasmError> {
        let mut value = 0i64;
        let mut shift = 0u32;
        loop {
            let byte = self.byte()?;
            if shift >= bits.div_ceil(7) * 7 {
                return Err(WasmError::Malformed("an integer is too long"));
            }
            value |= i64::from(byte & 0x7f) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                if shift < 64 && byte & 0x40 != 0 {
                    value |= -1i64 << shift;
                }
                return Ok(value);
            }
        }
    }

    pub(crate) fn u32(&mut self) -> Result<u32, WasmError> {
        u32::try_from(self.unsigned(32)?)
            .map_err(|_| WasmError::Malformed("an integer is out of range"))
    }

    fn count(&mut self) -> Result<u32, WasmError> {
        let count = self.u32()?;
        if count > MAX_ITEMS {
            return Err(WasmError::Unsupported(
                "a section with more than 100,000 items",
            ));
        }
        Ok(count)
    }

    fn name(&mut self) -> Result<String, WasmError> {
        let length = self.u32()? as usize;
        String::from_utf8(self.take(length)?.to_vec())
            .map_err(|_| WasmError::Malformed("a name is not UTF-8"))
    }

    fn value_type(&mut self) -> Result<u8, WasmError> {
        match self.byte()? {
            I32 => Ok(I32),
            I64 => Ok(I64),
            F32 => Ok(F32),
            F64 => Ok(F64),
            _ => Err(WasmError::Malformed("an unknown value type")),
        }
    }

    fn constant(&mut self, value_type: u8) -> Result<u64, WasmError> {
        let value = match (self.byte()?, value_type) {
            (0x41, I32) => u64::from(self.signed(32)? as i32 as u32),
            (0x42, I64) => self.signed(64)? as u64,
            (0x43, F32) => {
                let mut word = [0u8; 4];
                word.copy_from_slice(self.take(4)?);
                u64::from(u32::from_le_bytes(word))
            }
            (0x44, F64) => {
                let mut word = [0u8; 8];
                word.copy_from_slice(self.take(8)?);
                u64::from_le_bytes(word)
            }
            _ => {
                return Err(WasmError::Unsupported(
                    "an initializer other than a constant",
                ));
            }
        };
        if self.byte()? != 0x0b {
            return Err(WasmError::Malformed("an initializer does not end"));
        }
        Ok(value)
    }
}

impl Module {
    /// Reads a WebAssembly binary module.
    pub fn parse(bytes: &[u8]) -> Result<Self, WasmError> {
        let mut reader = Reader { bytes, at: 0 };
        if reader.take(4)? != b"\0asm" || reader.take(4)? != [1, 0, 0, 0] {
            return Err(WasmError::Malformed("not a WebAssembly 1.0 binary"));
        }
        let mut module = Module {
            types: Vec::new(),
            imports: Vec::new(),
            functions: Vec::new(),
            memory: None,
            globals: Vec::new(),
            exports: Vec::new(),
            data: Vec::new(),
            table: None,
            elements: Vec::new(),
            start: None,
            custom: Vec::new(),
            targets: OnceLock::new(),
            native: crate::native::NativeCode::default(),
        };
        let mut type_indices = Vec::new();
        while reader.at < bytes.len() {
            let id = reader.byte()?;
            let size = reader.u32()? as usize;
            let mut section = Reader {
                bytes: reader.take(size)?,
                at: 0,
            };
            match id {
                0 => {
                    let name = section.name()?;
                    if name.starts_with(KEPT_CUSTOM_PREFIX) {
                        let body = section.bytes.get(section.at..).unwrap_or_default();
                        module.custom.push((name, body.to_vec()));
                    }
                }
                1 => {
                    for _ in 0..section.count()? {
                        if section.byte()? != 0x60 {
                            return Err(WasmError::Malformed(
                                "a function type does not start with 0x60",
                            ));
                        }
                        let params = (0..section.count()?)
                            .map(|_| section.value_type())
                            .collect::<Result<_, _>>()?;
                        let results: Vec<u8> = (0..section.count()?)
                            .map(|_| section.value_type())
                            .collect::<Result<_, _>>()?;
                        module.types.push(FuncType { params, results });
                    }
                }
                2 => {
                    for _ in 0..section.count()? {
                        let from = section.name()?;
                        let name = section.name()?;
                        match section.byte()? {
                            0 => {
                                let type_index = section.u32()?;
                                module.imports.push(Import {
                                    module: from,
                                    name,
                                    type_index,
                                });
                            }
                            1 => return Err(WasmError::Unsupported("imported tables")),
                            2 => return Err(WasmError::Unsupported("imported memories")),
                            3 => return Err(WasmError::Unsupported("imported globals")),
                            _ => return Err(WasmError::Malformed("an import of an unknown kind")),
                        }
                    }
                }
                3 => {
                    for _ in 0..section.count()? {
                        type_indices.push(section.u32()?);
                    }
                }
                4 => {
                    let count = section.count()?;
                    if count > 1 {
                        return Err(WasmError::Unsupported("more than one table"));
                    }
                    if count == 1 {
                        if section.byte()? != 0x70 {
                            return Err(WasmError::Unsupported("a table of other than functions"));
                        }
                        let flags = section.byte()?;
                        let minimum = section.u32()?;
                        let maximum = match flags {
                            0 => None,
                            1 => Some(section.u32()?),
                            _ => return Err(WasmError::Malformed("a table's limits")),
                        };
                        if minimum > MOST_TABLE_ELEMENTS {
                            return Err(WasmError::Unsupported(
                                "a table of more than 1,000,000 elements",
                            ));
                        }
                        module.table = Some((minimum, maximum));
                    }
                }
                9 => {
                    for _ in 0..section.count()? {
                        if section.u32()? != 0 {
                            return Err(WasmError::Unsupported(
                                "passive or declared element segments",
                            ));
                        }
                        let offset = section.constant(I32)? as u32;
                        let functions = (0..section.count()?)
                            .map(|_| section.u32())
                            .collect::<Result<Vec<_>, _>>()?;
                        module.elements.push((offset, functions));
                    }
                }
                5 => {
                    let count = section.count()?;
                    if count > 1 {
                        return Err(WasmError::Malformed("more than one memory"));
                    }
                    if count == 1 {
                        let flags = section.byte()?;
                        let minimum = section.u32()?;
                        let maximum = match flags {
                            0 => None,
                            1 => Some(section.u32()?),
                            _ => return Err(WasmError::Unsupported("shared or 64-bit memory")),
                        };
                        module.memory = Some((minimum, maximum));
                    }
                }
                6 => {
                    for _ in 0..section.count()? {
                        let value_type = section.value_type()?;
                        let mutable = match section.byte()? {
                            0 => false,
                            1 => true,
                            _ => {
                                return Err(WasmError::Malformed(
                                    "a global's mutability is not 0 or 1",
                                ));
                            }
                        };
                        let init = section.constant(value_type)?;
                        module.globals.push(Global {
                            value_type,
                            mutable,
                            init,
                        });
                    }
                }
                7 => {
                    for _ in 0..section.count()? {
                        let name = section.name()?;
                        let kind = section.byte()?;
                        let index = section.u32()?;
                        if kind == 0 {
                            module.exports.push((name, index));
                        }
                    }
                }
                8 => module.start = Some(section.u32()?),
                10 => {
                    let count = section.count()?;
                    if count as usize != type_indices.len() {
                        return Err(WasmError::Malformed(
                            "the code and function sections differ in length",
                        ));
                    }
                    for type_index in &type_indices {
                        let size = section.u32()? as usize;
                        let mut body = Reader {
                            bytes: section.take(size)?,
                            at: 0,
                        };
                        let mut locals = Vec::new();
                        for _ in 0..body.count()? {
                            let repeat = body.u32()?;
                            let value_type = body.value_type()?;
                            if locals.len() + repeat as usize > 50_000 {
                                return Err(WasmError::Unsupported("more than 50,000 locals"));
                            }
                            locals.extend(std::iter::repeat_n(value_type, repeat as usize));
                        }
                        let code = body.bytes[body.at..].to_vec();
                        if code.last() != Some(&0x0b) {
                            return Err(WasmError::Malformed("a function body does not end"));
                        }
                        module.functions.push(Function {
                            type_index: *type_index,
                            locals,
                            code,
                        });
                    }
                }
                11 => {
                    for _ in 0..section.count()? {
                        if section.u32()? != 0 {
                            return Err(WasmError::Unsupported("passive data segments"));
                        }
                        let offset = section.constant(I32)? as u32;
                        let length = section.u32()? as usize;
                        module.data.push((offset, section.take(length)?.to_vec()));
                    }
                }
                12 => {}
                _ => return Err(WasmError::Malformed("an unknown section")),
            }
        }
        if module.functions.len() != type_indices.len() {
            return Err(WasmError::Malformed("functions have no code"));
        }
        let import_types = module.imports.iter().map(|import| import.type_index);
        for type_index in
            import_types.chain(module.functions.iter().map(|function| function.type_index))
        {
            if type_index as usize >= module.types.len() {
                return Err(WasmError::Malformed(
                    "a function names a type that does not exist",
                ));
            }
        }
        for (_, functions) in &module.elements {
            if functions
                .iter()
                .any(|index| *index as usize >= module.function_count())
            {
                return Err(WasmError::Malformed(
                    "an element names a function that does not exist",
                ));
            }
        }
        if let Some(start) = module.start {
            let starts_empty = module.signature_of(start).is_some_and(|signature| {
                signature.params.is_empty() && signature.results.is_empty()
            });
            if !starts_empty {
                return Err(WasmError::Malformed(
                    "the start function is missing or takes or returns values",
                ));
            }
        }
        if !module.elements.is_empty() && module.table.is_none() {
            return Err(WasmError::Malformed("elements without a table"));
        }
        for (_, index) in &module.exports {
            if *index as usize >= module.function_count() {
                return Err(WasmError::Malformed(
                    "an export names a function that does not exist",
                ));
            }
        }
        Ok(module)
    }

    /// The bytes of the custom section `name`, which begins with `eggdb.`; the others are not kept.
    pub fn custom_section(&self, name: &str) -> Option<&[u8]> {
        self.custom
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, bytes)| bytes.as_slice())
    }

    pub(crate) fn function_count(&self) -> usize {
        self.imports.len() + self.functions.len()
    }

    pub(crate) fn type_index_of(&self, index: u32) -> Option<u32> {
        let index = index as usize;
        match self.imports.get(index) {
            Some(import) => Some(import.type_index),
            None => Some(
                self.functions
                    .get(index.checked_sub(self.imports.len())?)?
                    .type_index,
            ),
        }
    }

    pub(crate) fn signature_of(&self, index: u32) -> Option<&FuncType> {
        self.types.get(self.type_index_of(index)? as usize)
    }

    /// The functions the module imports, as (module, name) pairs, in their index order.
    pub fn imports(&self) -> impl Iterator<Item = (&str, &str)> {
        self.imports
            .iter()
            .map(|import| (import.module.as_str(), import.name.as_str()))
    }

    /// The parameter and result types of the imported function `module`.`name`; `None` when it
    /// is not imported or uses a type outside the four number types.
    pub fn import_types(
        &self,
        module: &str,
        name: &str,
    ) -> Option<(Vec<ValueType>, Vec<ValueType>)> {
        let import = self
            .imports
            .iter()
            .find(|import| import.module == module && import.name == name)?;
        let signature = self.types.get(import.type_index as usize)?;
        let types = |codes: &[u8]| {
            codes
                .iter()
                .map(|code| ValueType::of(*code))
                .collect::<Option<Vec<_>>>()
        };
        Some((types(&signature.params)?, types(&signature.results)?))
    }

    /// The names of the exported functions.
    pub fn exports(&self) -> impl Iterator<Item = &str> {
        self.exports.iter().map(|(name, _)| name.as_str())
    }

    /// The parameter and result types of the function exported as `name`; `None` when it is
    /// not exported or uses a type outside the four number types.
    pub fn export_types(&self, name: &str) -> Option<(Vec<ValueType>, Vec<ValueType>)> {
        let index = self
            .exports
            .iter()
            .find(|(export, _)| export == name)
            .map(|(_, index)| *index)?;
        let signature = self.signature_of(index)?;
        let types = |codes: &[u8]| {
            codes
                .iter()
                .map(|code| ValueType::of(*code))
                .collect::<Option<Vec<_>>>()
        };
        Some((types(&signature.params)?, types(&signature.results)?))
    }

    /// How many results the function exported as `name` returns; WebAssembly's multi-value
    /// proposal lets a function return several.
    pub fn export_result_count(&self, name: &str) -> Option<usize> {
        let index = self
            .exports
            .iter()
            .find(|(export, _)| export == name)
            .map(|(_, index)| *index)?;
        self.signature_of(index)
            .map(|signature| signature.results.len())
    }

    /// The parameter types and the first result type (`None` for none) of the function
    /// exported as `name`.
    pub fn export_signature(&self, name: &str) -> Option<(Vec<ValueType>, Option<ValueType>)> {
        let index = self
            .exports
            .iter()
            .find(|(export, _)| export == name)
            .map(|(_, index)| *index)?;
        let signature = self.signature_of(index)?;
        let params = signature
            .params
            .iter()
            .map(|code| ValueType::of(*code))
            .collect::<Option<Vec<_>>>()?;
        let result = match signature.results.first() {
            Some(code) => Some(ValueType::of(*code)?),
            None => None,
        };
        Some((params, result))
    }
}

/// A WebAssembly value type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueType {
    /// `i32`.
    I32,
    /// `i64`.
    I64,
    /// `f32`.
    F32,
    /// `f64`.
    F64,
}

impl ValueType {
    fn of(code: u8) -> Option<Self> {
        match code {
            I32 => Some(Self::I32),
            I64 => Some(Self::I64),
            F32 => Some(Self::F32),
            F64 => Some(Self::F64),
            _ => None,
        }
    }
}
