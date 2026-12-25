use crate::arrays::{ArrayElement, ArrayValue};
use crate::datetime;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::interval::{Interval, IntervalFields};
use crate::numeric::Numeric;
use crate::pg_catalog::{CatalogType, RegValue};
use crate::type_affinity::TypeAffinity;
use std::cmp::Ordering;

/// A column type of the PostgreSQL dialect that this release stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlType {
    /// `smallint` (`int2`): a 16-bit signed integer.
    SmallInt,
    /// `integer` (`int`, `int4`): a 32-bit signed integer.
    Integer,
    /// `bigint` (`int8`): a 64-bit signed integer.
    BigInt,
    /// `real` (`float4`): an IEEE 754 single-precision number.
    Real,
    /// `double precision` (`float8`, `float`): an IEEE 754 double-precision number.
    Double,
    /// `boolean` (`bool`).
    Boolean,
    /// `text`: a string of any length.
    Text,
    /// `character varying(n)` (`varchar(n)`): a string of at most `n` characters, or of any
    /// length without `n`.
    Varchar(Option<u32>),
    /// `numeric(p, s)` (`decimal`): an exact decimal number, rounded to scale `s` and at most
    /// `p` digits when they are given.
    Numeric(Option<NumericModifier>),
    /// `date`: a day of the proleptic Gregorian calendar, 4713 BC to 5874897 AD.
    Date,
    /// `timestamp(p) without time zone`: a date and time of day to the microsecond, rounded to
    /// `p` fractional digits when `p` is given.
    Timestamp(Option<u8>),
    /// `timestamp(p) with time zone` (`timestamptz`): an instant, stored in UTC and shown in
    /// the session's time zone.
    TimestampTz(Option<u8>),
    /// `json`: JSON text, checked and kept as written.
    Json,
    /// `jsonb`: JSON in its normalized form (keys sorted, the last duplicate kept, whitespace
    /// and number formats canonical).
    Jsonb,
    /// `time(p) without time zone`: a time of day from 00:00:00 to 24:00:00 to the microsecond,
    /// rounded to `p` fractional digits when `p` is given.
    Time(Option<u8>),
    /// `time(p) with time zone` (`timetz`): a time of day and its offset from UTC.
    TimeTz(Option<u8>),
    /// `interval fields(p)`: a span of months, days and microseconds, truncated to `fields`
    /// and rounded to `p` fractional digits of a second when they are given.
    Interval {
        /// The fields kept, as in `interval year to month`.
        fields: Option<IntervalFields>,
        /// The fractional digits of a second kept, 0 to 6.
        precision: Option<u8>,
    },
    /// `bytea`: a string of bytes of any length.
    Bytea,
    /// `uuid`: a 128-bit universally unique identifier (RFC 9562).
    Uuid,
    /// `character(n)` (`char(n)`, `bpchar`): a string padded with spaces to `n` characters,
    /// whose trailing spaces do not count when it is compared; no limit without `n`.
    Bpchar(Option<u32>),
    /// A one-dimensional array of the element type, such as `integer[]`: a value of
    /// expressions and intermediate results, not stored in table columns.
    Array(ArrayElement),
    /// A type of PostgreSQL's system catalog, such as `oid`, `name` or `regclass`: a value of
    /// expressions and of the catalog's rows, not stored in table columns.
    Catalog(CatalogType),
    /// A type known by its definition: an enum, a composite type, a range type, a domain, or
    /// one of the base types `citext` and `hstore`.
    Defined(DefinedType),
    /// A value of any of SQLite's storage classes (an integer, a real, text or a blob): the type
    /// of a SQLite column of `TEXT`, `NUMERIC`, `REAL` or `BLOB` affinity, or without a declared
    /// type, whose rows may hold different classes. The affinity says what a value is turned
    /// into when it is stored.
    Dynamic(TypeAffinity),
}

/// A type known by its definition in the catalog rather than by the engine's storage alone:
/// an enum, a composite (row) type, a range type or a domain, either built in (`int4range`,
/// `record`) or created with `CREATE TYPE` or `CREATE DOMAIN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DefinedType {
    /// What kind of type it is.
    pub kind: DefinedKind,
    /// Its PostgreSQL type OID: PostgreSQL's own for a built-in type, the one given when the
    /// type was created otherwise.
    pub oid: u32,
}

/// The kinds of [`DefinedType`], as PostgreSQL's `pg_type.typtype` names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DefinedKind {
    /// An enum: one of a list of labels, ordered as they were listed.
    Enum,
    /// A composite type: a row of named fields, or `record` for a row of any fields.
    Composite,
    /// A range of values of a subtype, such as `int4range`.
    Range,
    /// A domain: a base type with `NOT NULL`, `CHECK` constraints and a default of its own.
    Domain,
    /// A built-in base type that PostgreSQL adds with an extension: `citext` or `hstore`.
    Base,
}

impl DefinedType {
    /// The type `record`: a row of any fields.
    pub const RECORD: Self = Self {
        kind: DefinedKind::Composite,
        oid: crate::records::RECORD_OID,
    };

    /// The type `pg_lsn`: a position in a server's log.
    pub const PG_LSN: Self = Self {
        kind: DefinedKind::Base,
        oid: 3220,
    };

    /// The type `citext`: text that compares by its case fold.
    pub const CITEXT: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::citext::CITEXT_OID,
    };

    /// The type `hstore`: text keys, each with a text value or `NULL`.
    pub const HSTORE: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::hstore::HSTORE_OID,
    };

    /// The type `vector`: pgvector's list of single-precision floats.
    pub const VECTOR: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::vector_type::VECTOR_OID,
    };

    /// The type `geometry`: PostGIS's geometry, kept as EWKB.
    pub const GEOMETRY: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::geometry_type::GEOMETRY_OID,
    };

    /// The type `tsvector`: a document's lexemes with their positions and weights.
    pub const TSVECTOR: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::text_types::TSVECTOR_OID,
    };

    /// The type `tsquery`: a text-search query of lexemes and operators.
    pub const TSQUERY: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::text_types::TSQUERY_OID,
    };

    /// The type `jsonpath`: an SQL/JSON path expression.
    pub const JSONPATH: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::text_types::JSONPATH_OID,
    };

    /// The type of `refcursor` table columns: a cursor's name kept as a value of its own type.
    pub const REFCURSOR: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::text_types::REFCURSOR_OID,
    };

    /// The type `inet`: a host address with an optional netmask.
    pub const INET: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::network_types::INET_OID,
    };

    /// The type `cidr`: a network address.
    pub const CIDR: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::network_types::CIDR_OID,
    };

    /// The type `macaddr`: a six-byte hardware address.
    pub const MACADDR: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::network_types::MACADDR_OID,
    };

    /// The type `macaddr8`: an eight-byte hardware address.
    pub const MACADDR8: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::network_types::MACADDR8_OID,
    };

    /// The type `bit`: a fixed-length bit string.
    pub const BIT: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::bit_strings::BIT_OID,
    };

    /// The type `bit varying`: a bit string of any length up to its limit.
    pub const VARBIT: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::bit_strings::VARBIT_OID,
    };

    /// The type `money`: a currency amount in cents.
    pub const MONEY: Self = Self {
        kind: DefinedKind::Base,
        oid: crate::money::MONEY_OID,
    };

    pub(crate) fn builtin_base_named(name: &str) -> Option<Self> {
        if let Some(kind) = crate::contrib_types::kind_named(name) {
            return Some(kind.defined_type());
        }
        match name {
            "money" => Some(Self::MONEY),
            "bit" => Some(Self::BIT),
            "varbit" | "bit varying" => Some(Self::VARBIT),
            name if crate::ranges::multiranges::builtin_named(name).is_some() => {
                crate::ranges::multiranges::builtin_named(name)
                    .map(|found| crate::ranges::multiranges::defined_type(found.oid))
            }
            "point" | "line" | "lseg" | "box" | "path" | "polygon" | "circle" => {
                crate::geometric_types::GeometricKind::ALL
                    .into_iter()
                    .find(|kind| kind.name() == name)
                    .map(crate::geometric_types::GeometricKind::defined_type)
            }
            "inet" => Some(Self::INET),
            "cidr" => Some(Self::CIDR),
            "macaddr" => Some(Self::MACADDR),
            "macaddr8" => Some(Self::MACADDR8),
            "tsvector" => Some(Self::TSVECTOR),
            "tsquery" => Some(Self::TSQUERY),
            "jsonpath" => Some(Self::JSONPATH),
            "citext" => Some(Self::CITEXT),
            "hstore" => Some(Self::HSTORE),
            "vector" => Some(Self::VECTOR),
            "geometry" => Some(Self::GEOMETRY),
            _ => None,
        }
    }

    pub(crate) fn builtin_base_name(oid: u32) -> Option<&'static str> {
        if let Some(kind) = crate::contrib_types::kind_of_oid(oid) {
            return Some(kind.name());
        }
        match oid {
            crate::citext::CITEXT_OID => Some("citext"),
            crate::text_types::TSVECTOR_OID => Some("tsvector"),
            crate::text_types::TSQUERY_OID => Some("tsquery"),
            crate::text_types::JSONPATH_OID => Some("jsonpath"),
            crate::text_types::REFCURSOR_OID => Some("refcursor"),
            crate::hstore::HSTORE_OID => Some("hstore"),
            crate::vector_type::VECTOR_OID => Some("vector"),
            crate::geometry_type::GEOMETRY_OID => Some("geometry"),
            crate::network_types::INET_OID => Some("inet"),
            crate::money::MONEY_OID => Some("money"),
            crate::bit_strings::BIT_OID => Some("bit"),
            crate::bit_strings::VARBIT_OID => Some("bit varying"),
            oid if crate::ranges::multiranges::builtin(oid).is_some() => {
                crate::ranges::multiranges::builtin(oid).map(|found| found.name)
            }
            oid if crate::geometric_types::GeometricKind::of_oid(oid).is_some() => {
                crate::geometric_types::GeometricKind::of_oid(oid)
                    .map(crate::geometric_types::GeometricKind::name)
            }
            crate::network_types::CIDR_OID => Some("cidr"),
            crate::network_types::MACADDR_OID => Some("macaddr"),
            crate::network_types::MACADDR8_OID => Some("macaddr8"),
            _ => None,
        }
    }

    pub(crate) fn enumerated(oid: u32) -> SqlType {
        SqlType::Defined(Self {
            kind: DefinedKind::Enum,
            oid,
        })
    }

    pub(crate) fn range(oid: u32) -> SqlType {
        SqlType::Defined(Self {
            kind: DefinedKind::Range,
            oid,
        })
    }
}

/// A value of a [`DefinedType`].
#[derive(Debug, Clone, PartialEq)]
pub enum DefinedValue {
    /// A label of an enum.
    Enum(crate::enums::EnumValue),
    /// A row of a composite type or a `record`.
    Record(crate::records::RecordValue),
    /// A range.
    Range(crate::ranges::RangeValue),
    /// A `citext` value, kept as written.
    Citext(String),
    /// An `hstore` value.
    Hstore(crate::hstore::HstoreValue),
    /// A `vector` value: its single-precision floats.
    Vector(Vec<f32>),
    /// A `geometry` value: its extended well-known binary, with its SRID.
    Geometry(Vec<u8>),
    /// A `tsvector` value, in its canonical text form.
    TsVector(String),
    /// A `tsquery` value, in its canonical text form.
    TsQuery(String),
    /// A `jsonpath` value, as written.
    JsonPath(String),
    /// A cursor's name read from a `refcursor` column.
    RefCursor(String),
    /// An `inet`, `cidr`, `macaddr` or `macaddr8` value.
    Network(crate::network_types::NetworkValue),
    /// A `money` amount in cents.
    Money(i64),
    /// A `bit` or `bit varying` value.
    Bits(crate::bit_strings::BitString),
    /// A value of one of the geometric types.
    Geometric(crate::geometric_types::GeometricValue),
    /// A multirange.
    Multirange(crate::ranges::multiranges::MultirangeValue),
    /// Text with a linguistic collation, as `COLLATE` makes it.
    Collated(crate::collations::CollatedText),
    /// A value of a contrib extension's type: `ltree`, `lquery`, `ltxtquery`, `query_int`, an
    /// isn number or a `cube`.
    Contrib(crate::contrib_types::ContribValue),
    /// A value of a base type an extension made with `CREATE TYPE ... (INPUT = ..., OUTPUT = ...)`.
    Extension(ExtensionValue),
}

/// A value of an extension's base type, kept as the text its output function gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionValue {
    /// Its type.
    pub type_oid: u32,
    /// Its text.
    pub text: String,
}

impl DefinedValue {
    /// The value's type.
    pub fn sql_type(&self) -> SqlType {
        match self {
            Self::Enum(value) => DefinedType::enumerated(value.type_oid),
            Self::Record(record) => SqlType::Defined(DefinedType {
                kind: DefinedKind::Composite,
                oid: record.type_oid,
            }),
            Self::Range(range) => DefinedType::range(range.type_oid),
            Self::Citext(_) => SqlType::Defined(DefinedType::CITEXT),
            Self::Hstore(_) => SqlType::Defined(DefinedType::HSTORE),
            Self::Vector(_) => SqlType::Defined(DefinedType::VECTOR),
            Self::Geometry(_) => SqlType::Defined(DefinedType::GEOMETRY),
            Self::TsVector(_) => SqlType::Defined(DefinedType::TSVECTOR),
            Self::TsQuery(_) => SqlType::Defined(DefinedType::TSQUERY),
            Self::JsonPath(_) => SqlType::Defined(DefinedType::JSONPATH),
            Self::RefCursor(_) => SqlType::Defined(DefinedType::REFCURSOR),
            Self::Network(network) => {
                SqlType::Defined(crate::network_types::defined_type(network.kind))
            }
            Self::Money(_) => SqlType::Defined(DefinedType::MONEY),
            Self::Bits(bits) => SqlType::Defined(if bits.varying {
                DefinedType::VARBIT
            } else {
                DefinedType::BIT
            }),
            Self::Geometric(geometric) => SqlType::Defined(geometric.kind.defined_type()),
            Self::Multirange(multirange) => SqlType::Defined(
                crate::ranges::multiranges::defined_type(multirange.type_oid),
            ),
            Self::Collated(_) => SqlType::Text,
            Self::Contrib(contrib) => SqlType::Defined(contrib.kind.defined_type()),
            Self::Extension(value) => SqlType::Defined(DefinedType {
                kind: DefinedKind::Base,
                oid: value.type_oid,
            }),
        }
    }

    /// The value as PostgreSQL prints it in text form.
    pub fn to_text(&self) -> String {
        match self {
            Self::Enum(value) => value.label.clone(),
            Self::Record(record) => crate::records::format_text(record),
            Self::Range(range) => crate::ranges::format_text(range),
            Self::Citext(text) => text.clone(),
            Self::Hstore(hstore) => crate::hstore::to_text(hstore),
            Self::Vector(values) => crate::vector_type::to_text(values),
            Self::Geometry(ewkb) => crate::geometry_type::to_text(ewkb),
            Self::TsVector(text)
            | Self::TsQuery(text)
            | Self::JsonPath(text)
            | Self::RefCursor(text) => text.clone(),
            Self::Network(network) => network.text.clone(),
            Self::Money(cents) => crate::money::to_text(*cents),
            Self::Bits(bits) => bits.bits.clone(),
            Self::Geometric(geometric) => crate::geometric_types::to_text(geometric),
            Self::Multirange(multirange) => crate::ranges::multiranges::format(multirange),
            Self::Collated(collated) => collated.text.clone(),
            Self::Contrib(contrib) => contrib.text.clone(),
            Self::Extension(value) => value.text.clone(),
        }
    }
}

/// The precision and scale of a `numeric(p, s)` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NumericModifier {
    /// The total number of significant digits, 1 to 1000.
    pub precision: u16,
    /// The number of digits after the decimal point, -1000 to 1000.
    pub scale: i16,
}

impl SqlType {
    /// The name PostgreSQL gives the type in messages, such as `double precision`.
    pub fn name(self) -> String {
        match self {
            Self::SmallInt => "smallint".into(),
            Self::Integer => "integer".into(),
            Self::BigInt => "bigint".into(),
            Self::Real => "real".into(),
            Self::Double => "double precision".into(),
            Self::Boolean => "boolean".into(),
            Self::Text => "text".into(),
            Self::Varchar(None) => "character varying".into(),
            Self::Varchar(Some(length)) => format!("character varying({length})"),
            Self::Numeric(None) => "numeric".into(),
            Self::Numeric(Some(modifier)) => {
                format!("numeric({},{})", modifier.precision, modifier.scale)
            }
            Self::Date => "date".into(),
            Self::Timestamp(None) => "timestamp without time zone".into(),
            Self::Timestamp(Some(precision)) => {
                format!("timestamp({precision}) without time zone")
            }
            Self::TimestampTz(None) => "timestamp with time zone".into(),
            Self::TimestampTz(Some(precision)) => {
                format!("timestamp({precision}) with time zone")
            }
            Self::Json => "json".into(),
            Self::Jsonb => "jsonb".into(),
            Self::Time(precision) => {
                format!("time{} without time zone", precision_suffix(precision))
            }
            Self::TimeTz(precision) => {
                format!("time{} with time zone", precision_suffix(precision))
            }
            Self::Interval { fields, precision } => {
                let fields = fields.map_or(String::new(), |fields| format!(" {}", fields.name()));
                format!("interval{fields}{}", precision_suffix(precision))
            }
            Self::Bytea => "bytea".into(),
            Self::Uuid => "uuid".into(),
            Self::Bpchar(None) => "bpchar".into(),
            Self::Bpchar(Some(length)) => format!("character({length})"),
            Self::Array(element) => element.type_name(),
            Self::Catalog(kind) => kind.name().to_owned(),
            Self::Defined(defined) => crate::user_types::type_name(defined),
            Self::Dynamic(affinity) => affinity.type_name().into(),
        }
    }

    pub(crate) fn internal_name(self) -> &'static str {
        match self {
            Self::SmallInt => "int2",
            Self::Integer => "int4",
            Self::BigInt => "int8",
            Self::Real => "float4",
            Self::Double => "float8",
            Self::Boolean => "bool",
            Self::Text => "text",
            Self::Varchar(_) => "varchar",
            Self::Numeric(_) => "numeric",
            Self::Date => "date",
            Self::Timestamp(_) => "timestamp",
            Self::TimestampTz(_) => "timestamptz",
            Self::Json => "json",
            Self::Jsonb => "jsonb",
            Self::Time(_) => "time",
            Self::TimeTz(_) => "timetz",
            Self::Interval { .. } => "interval",
            Self::Bytea => "bytea",
            Self::Uuid => "uuid",
            Self::Bpchar(_) => "bpchar",
            Self::Array(element) => element.internal_name(),
            Self::Catalog(kind) => kind.internal_name(),
            Self::Defined(defined) => match defined.kind {
                DefinedKind::Enum => "anyenum",
                DefinedKind::Composite => "record",
                DefinedKind::Range => "anyrange",
                DefinedKind::Domain => "domain",
                DefinedKind::Base => DefinedType::builtin_base_name(defined.oid).unwrap_or("text"),
            },
            Self::Dynamic(_) => "blob",
        }
    }

    pub(crate) fn defined(self) -> Option<DefinedType> {
        match self {
            Self::Defined(defined) => Some(defined),
            _ => None,
        }
    }

    pub(crate) fn is_numeric(self) -> bool {
        matches!(
            self,
            Self::SmallInt
                | Self::Integer
                | Self::BigInt
                | Self::Real
                | Self::Double
                | Self::Numeric(_)
        )
    }

    pub(crate) fn without_modifier(self) -> Self {
        match self {
            Self::Numeric(_) => Self::Numeric(None),
            Self::Timestamp(_) => Self::Timestamp(None),
            Self::TimestampTz(_) => Self::TimestampTz(None),
            Self::Time(_) => Self::Time(None),
            Self::TimeTz(_) => Self::TimeTz(None),
            Self::Interval { .. } => Self::Interval {
                fields: None,
                precision: None,
            },
            Self::Bpchar(_) => Self::Bpchar(None),
            other => other,
        }
    }

    pub(crate) fn is_datetime(self) -> bool {
        matches!(self, Self::Date | Self::Timestamp(_) | Self::TimestampTz(_))
    }

    pub(crate) fn is_json(self) -> bool {
        matches!(self, Self::Json | Self::Jsonb)
    }

    pub(crate) fn is_float(self) -> bool {
        matches!(self, Self::Real | Self::Double)
    }

    pub(crate) fn is_string(self) -> bool {
        matches!(self, Self::Text | Self::Varchar(_))
            || matches!(self, Self::Catalog(kind) if kind.is_text_like())
    }

    pub(crate) fn is_character(self) -> bool {
        self.is_string() || matches!(self, Self::Bpchar(_))
    }

    pub(crate) const INTERVAL: Self = Self::Interval {
        fields: None,
        precision: None,
    };

    pub(crate) const VOID: Self = Self::Catalog(crate::pg_catalog::CatalogType::Void);

    pub(crate) const DYNAMIC: Self = Self::Dynamic(TypeAffinity::Blob);

    /// How a column of this type compares text, when it was declared with one of SQLite's
    /// collations.
    pub(crate) fn text_order(self) -> Option<crate::collations::TextOrder> {
        match self {
            Self::Dynamic(affinity) => affinity.text_order(),
            _ => None,
        }
    }

    pub(crate) fn is_dynamic(self) -> bool {
        matches!(self, Self::Dynamic(_))
    }

    fn integer_range(self) -> Option<(i64, i64)> {
        match self {
            Self::SmallInt => Some((i16::MIN.into(), i16::MAX.into())),
            Self::Integer => Some((i32::MIN.into(), i32::MAX.into())),
            Self::BigInt => Some((i64::MIN, i64::MAX)),
            _ => None,
        }
    }
}

/// A value of the PostgreSQL dialect: SQL's NULL or a value of one [`SqlType`].
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// SQL's NULL.
    Null,
    /// A `boolean`.
    Boolean(bool),
    /// A `smallint`.
    SmallInt(i16),
    /// An `integer`.
    Integer(i32),
    /// A `bigint`.
    BigInt(i64),
    /// A `real`.
    Real(f32),
    /// A `double precision`.
    Double(f64),
    /// A `text` or `character varying`.
    Text(String),
    /// A `numeric`.
    Numeric(Numeric),
    /// A `date`: days since 2000-01-01.
    Date(i32),
    /// A `timestamp without time zone`: microseconds since 2000-01-01 00:00:00.
    Timestamp(i64),
    /// A `timestamp with time zone`: microseconds since 2000-01-01 00:00:00 UTC.
    TimestampTz(i64),
    /// A `json` value: its text as written.
    Json(String),
    /// A `jsonb` value: its normalized text.
    Jsonb(String),
    /// A `time without time zone`: microseconds since midnight, 0 to 86,400,000,000
    /// (24:00:00).
    Time(i64),
    /// A `time with time zone`.
    TimeTz {
        /// Microseconds since midnight in the value's own offset, 0 to 86,400,000,000.
        micros: i64,
        /// The offset east of UTC, in seconds.
        offset_seconds: i32,
    },
    /// An `interval`.
    Interval(Interval),
    /// A `bytea`.
    Bytea(Vec<u8>),
    /// A `uuid`, as its 16 bytes.
    Uuid([u8; 16]),
    /// A `character(n)`: its text, padded with spaces to the column's length.
    Bpchar(String),
    /// A one-dimensional array.
    Array(Box<ArrayValue>),
    /// An `oid` (or an `xid`): an unsigned 32-bit identifier.
    Oid(u32),
    /// A `reg*` value: an object identifier shown as the object's name.
    Reg(Box<RegValue>),
    /// A value of an enum, a composite type or a range type.
    Defined(Box<DefinedValue>),
}

impl Value {
    /// Whether the value is an infinite or not-a-number date, time stamp or number, which
    /// MySQL's and SQL Server's types can't hold.
    pub fn is_unbounded(&self) -> bool {
        match self {
            Self::Date(days) => crate::datetime::is_infinite_date(*days),
            Self::Timestamp(micros) | Self::TimestampTz(micros) => {
                crate::datetime::is_infinite_timestamp(*micros)
            }
            Self::Numeric(number) => number.is_nan() || number.is_infinite(),
            Self::Double(number) => !number.is_finite(),
            Self::Real(number) => !number.is_finite(),
            _ => false,
        }
    }

    /// Whether the value is a date or a time stamp.
    pub fn is_date_or_timestamp(&self) -> bool {
        matches!(
            self,
            Self::Date(_) | Self::Timestamp(_) | Self::TimestampTz(_)
        )
    }

    /// The value's type, or `None` for NULL.
    pub fn sql_type(&self) -> Option<SqlType> {
        Some(match self {
            Self::Null => return None,
            Self::Boolean(_) => SqlType::Boolean,
            Self::SmallInt(_) => SqlType::SmallInt,
            Self::Integer(_) => SqlType::Integer,
            Self::BigInt(_) => SqlType::BigInt,
            Self::Real(_) => SqlType::Real,
            Self::Double(_) => SqlType::Double,
            Self::Text(_) => SqlType::Text,
            Self::Numeric(_) => SqlType::Numeric(None),
            Self::Date(_) => SqlType::Date,
            Self::Timestamp(_) => SqlType::Timestamp(None),
            Self::TimestampTz(_) => SqlType::TimestampTz(None),
            Self::Json(_) => SqlType::Json,
            Self::Jsonb(_) => SqlType::Jsonb,
            Self::Time(_) => SqlType::Time(None),
            Self::TimeTz { .. } => SqlType::TimeTz(None),
            Self::Interval(_) => SqlType::INTERVAL,
            Self::Bytea(_) => SqlType::Bytea,
            Self::Uuid(_) => SqlType::Uuid,
            Self::Bpchar(_) => SqlType::Bpchar(None),
            Self::Array(array) => SqlType::Array(array.element),
            Self::Oid(_) => SqlType::Catalog(CatalogType::Oid),
            Self::Reg(reg) => SqlType::Catalog(CatalogType::Reg(reg.kind)),
            Self::Defined(defined) => defined.sql_type(),
        })
    }

    /// Whether the value is NULL.
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub(crate) fn type_name(&self) -> String {
        self.sql_type()
            .map_or_else(|| "unknown".to_owned(), SqlType::name)
    }

    /// The value as a 64-bit integer, when it is a `smallint`, `integer` or `bigint`.
    pub fn as_integer(&self) -> Option<i64> {
        match *self {
            Self::SmallInt(value) => Some(value.into()),
            Self::Integer(value) => Some(value.into()),
            Self::BigInt(value) => Some(value),
            _ => None,
        }
    }

    /// The value as a double-precision number, when it is a number of any type.
    pub fn as_float(&self) -> Option<f64> {
        match self {
            Self::Real(value) => Some(f64::from(*value)),
            Self::Double(value) => Some(*value),
            Self::Numeric(value) => Some(value.to_f64()),
            _ => self.as_integer().map(|value| value as f64),
        }
    }

    pub(crate) fn as_numeric(&self) -> Option<Numeric> {
        match self {
            Self::Numeric(value) => Some(value.clone()),
            _ => self.as_integer().map(Numeric::from_i64),
        }
    }

    /// The value as [`Value::to_text`] prints it, with a `timestamp with time zone` shown in
    /// `zone` instead of the running statement's time zone.
    pub fn to_text_in(&self, zone: crate::time_zones::TimeZone) -> Option<String> {
        match self {
            Self::TimestampTz(micros) => Some(datetime::format_timestamptz_in(*micros, zone)),
            other => other.to_text(),
        }
    }

    /// The value as PostgreSQL prints it in text form: `t` and `f` for booleans, floating
    /// point in the shortest form that reads back exactly, dates and times in the ISO style
    /// (a `timestamp with time zone` in the time zone of the statement running on this thread,
    /// else UTC), and `None` for NULL.
    pub fn to_text(&self) -> Option<String> {
        Some(match self {
            Self::Null => return None,
            Self::Boolean(true) => "t".into(),
            Self::Boolean(false) => "f".into(),
            Self::SmallInt(value) => value.to_string(),
            Self::Integer(value) => value.to_string(),
            Self::BigInt(value) => value.to_string(),
            Self::Real(value) => format_float(f64::from(*value), format!("{value:e}"), 6),
            Self::Double(value) => format_float(*value, format!("{value:e}"), 15),
            Self::Text(text) | Self::Json(text) | Self::Jsonb(text) | Self::Bpchar(text) => {
                text.clone()
            }
            Self::Numeric(value) => value.to_string(),
            Self::Date(days) => {
                crate::date_style::styled_date(*days, crate::date_style::DateStyle::current())
            }
            Self::Timestamp(micros) => crate::date_style::styled_timestamp(
                *micros,
                crate::date_style::DateStyle::current(),
            ),
            Self::TimestampTz(micros) => crate::date_style::styled_timestamptz(
                *micros,
                crate::date_style::DateStyle::current(),
            ),
            Self::Time(micros) => datetime::format_time(*micros),
            Self::TimeTz {
                micros,
                offset_seconds,
            } => datetime::format_time_tz(*micros, *offset_seconds),
            Self::Interval(interval) => crate::interval_style::styled(
                interval,
                crate::interval_style::IntervalStyle::current(),
            ),
            Self::Bytea(bytes) => crate::bytea::format_hex(bytes),
            Self::Uuid(bytes) => crate::bytea::format_uuid(bytes),
            Self::Array(array) => crate::arrays::format_text(array),
            Self::Oid(oid) => oid.to_string(),
            Self::Reg(reg) => reg.name.clone(),
            Self::Defined(defined) => defined.to_text(),
        })
    }

    pub(crate) fn character_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Bpchar(text) => Some(without_trailing_spaces(text)),
            Self::Defined(defined) => match defined.as_ref() {
                DefinedValue::JsonPath(text) => Some(text),
                DefinedValue::Collated(collated) => Some(&collated.text),
                _ => None,
            },
            _ => None,
        }
    }
}

fn precision_suffix(precision: Option<u8>) -> String {
    precision.map_or(String::new(), |precision| format!("({precision})"))
}

pub(crate) fn without_trailing_spaces(text: &str) -> &str {
    text.trim_end_matches(' ')
}

fn format_float(value: f64, scientific: String, fixed_below_exponent: i32) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.into();
    }
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if exponent < -4 || exponent >= fixed_below_exponent {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{mantissa}e{sign}{:02}", exponent.unsigned_abs());
    }
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if exponent < 0 {
        out.push_str("0.");
        for _ in 0..(-exponent - 1) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        let whole = exponent as usize + 1;
        if digits.len() <= whole {
            out.push_str(&digits);
            for _ in digits.len()..whole {
                out.push('0');
            }
        } else {
            out.push_str(&digits[..whole]);
            out.push('.');
            out.push_str(&digits[whole..]);
        }
    }
    out
}

pub(crate) fn out_of_range(sql_type: SqlType) -> SqlError {
    SqlError::new(
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        format!("{} out of range", sql_type.name()),
    )
}

pub(crate) fn float_overflow() -> SqlError {
    SqlError::new(
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        "value out of range: overflow",
    )
}

pub(crate) fn integer_value(value: i64, sql_type: SqlType) -> SqlResult<Value> {
    Ok(match sql_type {
        SqlType::SmallInt => {
            Value::SmallInt(i16::try_from(value).map_err(|_| out_of_range(sql_type))?)
        }
        SqlType::Integer => {
            Value::Integer(i32::try_from(value).map_err(|_| out_of_range(sql_type))?)
        }
        _ => Value::BigInt(value),
    })
}

fn rounded_to_integer(value: f64, sql_type: SqlType) -> SqlResult<Value> {
    let rounded = value.round_ties_even();
    let low = sql_type.integer_range().map_or(i64::MIN, |(low, _)| low) as f64;
    if !rounded.is_finite() || rounded < low || rounded >= -low {
        return Err(out_of_range(sql_type));
    }
    integer_value(rounded as i64, sql_type)
}

fn real_value(value: f64) -> SqlResult<Value> {
    let narrowed = value as f32;
    if narrowed.is_infinite() && value.is_finite() {
        return Err(float_overflow());
    }
    if narrowed == 0.0 && value != 0.0 {
        return Err(SqlError::new(
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            "value out of range: underflow",
        ));
    }
    Ok(Value::Real(narrowed))
}

pub(crate) fn parse_input(text: &str, sql_type: SqlType) -> SqlResult<Value> {
    let invalid = || {
        SqlError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!(
                "invalid input syntax for type {}: \"{text}\"",
                sql_type.name()
            ),
        )
    };
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace());
    match sql_type {
        SqlType::SmallInt | SqlType::Integer | SqlType::BigInt => {
            let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
            if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(invalid());
            }
            let parsed: i64 = trimmed
                .parse()
                .map_err(|_| input_out_of_range(text, sql_type))?;
            integer_value(parsed, sql_type).map_err(|_| input_out_of_range(text, sql_type))
        }
        SqlType::Real | SqlType::Double => {
            let unsigned = trimmed.trim_start_matches(['+', '-']);
            let special = ["nan", "inf", "infinity"]
                .iter()
                .any(|word| unsigned.eq_ignore_ascii_case(word));
            let looks_numeric = !unsigned.is_empty()
                && unsigned
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || b".eE+-".contains(&byte));
            if !special && !looks_numeric {
                return Err(invalid());
            }
            let parsed: f64 = trimmed.parse().map_err(|_| invalid())?;
            if parsed.is_infinite() && !special {
                return Err(input_out_of_range(text, sql_type));
            }
            if sql_type == SqlType::Real {
                real_value(parsed).map_err(|_| input_out_of_range(text, sql_type))
            } else {
                Ok(Value::Double(parsed))
            }
        }
        SqlType::Boolean => {
            let lower = trimmed.to_ascii_lowercase();
            let is_prefix_of = |word: &str| !lower.is_empty() && word.starts_with(lower.as_str());
            if lower == "1" || lower == "on" || is_prefix_of("true") || is_prefix_of("yes") {
                Ok(Value::Boolean(true))
            } else if lower == "0" || lower == "off" || is_prefix_of("false") || is_prefix_of("no")
            {
                Ok(Value::Boolean(false))
            } else {
                Err(invalid())
            }
        }
        SqlType::Text | SqlType::Varchar(_) | SqlType::Bpchar(_) => {
            assign_string(text.to_owned(), sql_type, Conversion::Assignment)
        }
        SqlType::Time(precision) => {
            let micros = if crate::constraints::current_dialect() == crate::Dialect::MySql {
                datetime::parse_mysql_time(text)?
            } else {
                datetime::parse_time_of_day(text, false)?.0
            };
            Ok(Value::Time(time_value(micros, precision)))
        }
        SqlType::TimeTz(precision) => {
            let (micros, offset_seconds) = datetime::parse_time_of_day(text, true)?;
            Ok(Value::TimeTz {
                micros: time_value(micros, precision),
                offset_seconds,
            })
        }
        SqlType::Interval { fields, precision } => Interval::parse(text, fields)
            .and_then(|interval| interval.with_modifier(fields, precision))
            .map(Value::Interval),
        SqlType::Bytea => crate::bytea::from_text(text).map(Value::Bytea),
        SqlType::Uuid => crate::bytea::parse_uuid(text).map(Value::Uuid),
        SqlType::Numeric(modifier) => numeric_value(numeric_input(text)?, modifier),
        SqlType::Date if crate::constraints::current_dialect() == crate::Dialect::MySql => {
            datetime::parse_mysql_date(text).map(Value::Date)
        }
        SqlType::Date => datetime::parse_date(text).map(Value::Date),
        SqlType::Timestamp(precision) | SqlType::TimestampTz(precision)
            if crate::constraints::current_dialect() == crate::Dialect::MySql =>
        {
            let with_zone = matches!(sql_type, SqlType::TimestampTz(_));
            match datetime::parse_mysql_timestamp(text, with_zone)? {
                datetime::MYSQL_ZERO_TIMESTAMP => Ok(if with_zone {
                    Value::TimestampTz(datetime::MYSQL_ZERO_TIMESTAMP)
                } else {
                    Value::Timestamp(datetime::MYSQL_ZERO_TIMESTAMP)
                }),
                micros => timestamp_value(micros, precision, with_zone),
            }
        }
        SqlType::Timestamp(precision) => {
            timestamp_value(datetime::parse_timestamp(text, false)?, precision, false)
        }
        SqlType::TimestampTz(precision) => {
            timestamp_value(datetime::parse_timestamp(text, true)?, precision, true)
        }
        SqlType::Json => {
            crate::json::validate(text)?;
            Ok(Value::Json(text.to_owned()))
        }
        SqlType::Jsonb => crate::json::normalize(text).map(Value::Jsonb),
        SqlType::Array(element) => crate::arrays::parse_array_text(text, element)
            .map(|array| Value::Array(Box::new(array))),
        SqlType::Catalog(kind) => crate::pg_catalog::parse_input(text, kind),
        SqlType::Defined(defined) => crate::user_types::parse_input(text, defined),
        SqlType::Dynamic(affinity) => Ok(affinity.stored(Value::Text(text.to_owned()))),
    }
}

pub(crate) fn storage_class_value(value: Value) -> Value {
    match value {
        Value::SmallInt(number) => Value::BigInt(i64::from(number)),
        Value::Integer(number) => Value::BigInt(i64::from(number)),
        Value::Boolean(flag) => Value::BigInt(i64::from(flag)),
        Value::Real(number) => Value::Double(f64::from(number)),
        Value::Numeric(number) => match number.integral_value().map(i64::try_from) {
            Some(Ok(whole)) => Value::BigInt(whole),
            _ => Value::Double(number.to_f64()),
        },
        Value::Null | Value::BigInt(_) | Value::Double(_) | Value::Text(_) | Value::Bytea(_) => {
            value
        }
        other => other.to_text().map_or(Value::Null, Value::Text),
    }
}

fn storage_class_rank(value: &Value) -> Option<u8> {
    match value {
        Value::SmallInt(_)
        | Value::Integer(_)
        | Value::BigInt(_)
        | Value::Real(_)
        | Value::Double(_)
        | Value::Numeric(_) => Some(1),
        Value::Text(_) | Value::Bpchar(_) => Some(2),
        Value::Defined(_) => crate::collations::collated_of(value).map(|_| 2),
        Value::Bytea(_) => Some(3),
        _ => None,
    }
}

fn different_storage_classes(left: &Value, right: &Value) -> Option<Ordering> {
    let (left_rank, right_rank) = (storage_class_rank(left)?, storage_class_rank(right)?);
    (left_rank != right_rank && crate::constraints::current_dialect() == crate::Dialect::Sqlite)
        .then(|| left_rank.cmp(&right_rank))
}

fn exact_integer_and_real(left: &Value, right: &Value) -> Option<Ordering> {
    if crate::constraints::current_dialect() != crate::Dialect::Sqlite {
        return None;
    }
    match (left.as_integer(), right.as_integer()) {
        (Some(_), Some(_)) | (None, None) => None,
        (Some(integer), None) => Some(integer_against_real(integer, right.as_float()?)),
        (None, Some(integer)) => Some(integer_against_real(integer, left.as_float()?).reverse()),
    }
}

pub(crate) fn integer_against_real(integer: i64, real: f64) -> Ordering {
    const TWO_TO_63: f64 = 9_223_372_036_854_775_808.0;
    if real.is_nan() || real >= TWO_TO_63 {
        return Ordering::Less;
    }
    if real < -TWO_TO_63 {
        return Ordering::Greater;
    }
    let whole = real.trunc();
    match integer.cmp(&(whole as i64)) {
        Ordering::Equal if real > whole => Ordering::Less,
        Ordering::Equal if real < whole => Ordering::Greater,
        ordering => ordering,
    }
}

fn numeric_input(text: &str) -> SqlResult<Numeric> {
    if crate::constraints::current_dialect() == crate::Dialect::PostgreSql {
        Numeric::parse_with_infinity(text)
    } else {
        Numeric::parse(text)
    }
}

fn exact_of_double(number: f64) -> SqlResult<Numeric> {
    if number.is_infinite() && crate::constraints::current_dialect() == crate::Dialect::PostgreSql {
        return Ok(Numeric::infinity(number < 0.0));
    }
    Numeric::from_f64(number, 15)
}

pub(crate) fn numeric_value(value: Numeric, modifier: Option<NumericModifier>) -> SqlResult<Value> {
    match modifier {
        None => Ok(Value::Numeric(value)),
        Some(modifier) => value
            .with_modifier(i64::from(modifier.precision), i64::from(modifier.scale))
            .map(Value::Numeric),
    }
}

fn time_value(micros: i64, precision: Option<u8>) -> i64 {
    precision.map_or(micros, |precision| datetime::round_time(micros, precision))
}

fn convert_time(value: &Value, target: SqlType) -> Option<SqlResult<Value>> {
    let local_time = |micros: i64| datetime::utc_to_local(micros).map(datetime::time_of_timestamp);
    Some(match (target, value) {
        (SqlType::Time(precision), Value::Time(micros)) => {
            Ok(Value::Time(time_value(*micros, precision)))
        }
        (SqlType::Time(precision), Value::TimeTz { micros, .. }) => {
            Ok(Value::Time(time_value(*micros, precision)))
        }
        (SqlType::Time(precision), Value::Timestamp(micros)) => Ok(Value::Time(time_value(
            datetime::time_of_timestamp(*micros),
            precision,
        ))),
        (SqlType::Time(precision), Value::TimestampTz(micros)) => {
            local_time(*micros).map(|micros| Value::Time(time_value(micros, precision)))
        }
        (SqlType::Time(precision), Value::Interval(interval)) => Ok(Value::Time(time_value(
            datetime::wrap_time(i128::from(interval.micros)),
            precision,
        ))),
        (
            SqlType::TimeTz(precision),
            Value::TimeTz {
                micros,
                offset_seconds,
            },
        ) => Ok(Value::TimeTz {
            micros: time_value(*micros, precision),
            offset_seconds: *offset_seconds,
        }),
        (SqlType::TimeTz(precision), Value::Time(micros)) => Ok(Value::TimeTz {
            micros: time_value(*micros, precision),
            offset_seconds: datetime::session_offset_now(),
        }),
        (SqlType::TimeTz(precision), Value::TimestampTz(micros)) => {
            local_time(*micros).map(|local| Value::TimeTz {
                micros: time_value(local, precision),
                offset_seconds: datetime::session_offset_at(*micros),
            })
        }
        (SqlType::Interval { fields, precision }, Value::Interval(interval)) => interval
            .with_modifier(fields, precision)
            .map(Value::Interval),
        (SqlType::Interval { fields, precision }, Value::Time(micros)) => Interval {
            months: 0,
            days: 0,
            micros: *micros,
        }
        .with_modifier(fields, precision)
        .map(Value::Interval),
        _ => return None,
    })
}

fn timestamp_value(micros: i64, precision: Option<u8>, zoned: bool) -> SqlResult<Value> {
    let micros = match precision {
        Some(precision) => datetime::round_to_precision(micros, precision)?,
        None => micros,
    };
    Ok(if zoned {
        Value::TimestampTz(micros)
    } else {
        Value::Timestamp(micros)
    })
}

fn convert_datetime(value: &Value, target: SqlType) -> Option<SqlResult<Value>> {
    let local = |micros: i64| datetime::utc_to_local(micros);
    Some(match (target, value) {
        (SqlType::Date, Value::Date(_)) => Ok(value.clone()),
        (SqlType::Date, Value::Timestamp(micros)) => {
            Ok(Value::Date(datetime::timestamp_to_date(*micros)))
        }
        (SqlType::Date, Value::TimestampTz(micros)) => {
            local(*micros).map(|local| Value::Date(datetime::timestamp_to_date(local)))
        }
        (SqlType::Timestamp(precision), Value::Date(days)) => datetime::date_to_timestamp(*days)
            .and_then(|micros| timestamp_value(micros, precision, false)),
        (SqlType::Timestamp(precision), Value::Timestamp(micros)) => {
            timestamp_value(*micros, precision, false)
        }
        (SqlType::Timestamp(precision), Value::TimestampTz(micros)) => {
            local(*micros).and_then(|local| timestamp_value(local, precision, false))
        }
        (SqlType::TimestampTz(precision), Value::Date(days)) => datetime::date_to_timestamp(*days)
            .and_then(datetime::local_to_utc)
            .and_then(|micros| timestamp_value(micros, precision, true)),
        (SqlType::TimestampTz(precision), Value::Timestamp(micros)) => {
            datetime::local_to_utc(*micros)
                .and_then(|micros| timestamp_value(micros, precision, true))
        }
        (SqlType::TimestampTz(precision), Value::TimestampTz(micros)) => {
            timestamp_value(*micros, precision, true)
        }
        _ => return None,
    })
}

fn input_out_of_range(text: &str, sql_type: SqlType) -> SqlError {
    SqlError::new(
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        format!(
            "value \"{text}\" is out of range for type {}",
            sql_type.name()
        ),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Conversion {
    Explicit,
    Assignment,
}

fn assign_string(text: String, sql_type: SqlType, conversion: Conversion) -> SqlResult<Value> {
    if let SqlType::Bpchar(length) = sql_type {
        return padded(text, length, conversion);
    }
    let SqlType::Varchar(Some(limit)) = sql_type else {
        return Ok(Value::Text(text));
    };
    let limit = limit as usize;
    let Some((cut, _)) = text.char_indices().nth(limit) else {
        return Ok(Value::Text(text));
    };
    if conversion == Conversion::Explicit || text[cut..].chars().all(|c| c == ' ') {
        let mut text = text;
        text.truncate(cut);
        return Ok(Value::Text(text));
    }
    Err(SqlError::new(
        SqlState::STRING_DATA_RIGHT_TRUNCATION,
        format!("value too long for type {}", sql_type.name()),
    ))
}

fn padded(text: String, length: Option<u32>, conversion: Conversion) -> SqlResult<Value> {
    let Some(length) = length else {
        return Ok(Value::Bpchar(text));
    };
    let length = length as usize;
    match text.char_indices().nth(length) {
        Some((cut, _)) => {
            if conversion == Conversion::Explicit || text[cut..].chars().all(|c| c == ' ') {
                let mut text = text;
                text.truncate(cut);
                Ok(Value::Bpchar(text))
            } else {
                Err(SqlError::new(
                    SqlState::STRING_DATA_RIGHT_TRUNCATION,
                    format!("value too long for type character({length})"),
                ))
            }
        }
        None => {
            let count = text.chars().count();
            let mut text = text;
            text.extend(std::iter::repeat_n(' ', length - count));
            Ok(Value::Bpchar(text))
        }
    }
}

pub(crate) fn convert(value: Value, target: SqlType, conversion: Conversion) -> SqlResult<Value> {
    let value = crate::collations::without_order(value);
    let Some(source) = value.sql_type() else {
        return Ok(Value::Null);
    };
    if let SqlType::Array(element) = target {
        return crate::arrays::convert_to(value, element, conversion);
    }
    if let SqlType::Catalog(kind) = target {
        return crate::pg_catalog::convert(value, kind, conversion);
    }
    if let SqlType::Defined(defined) = target {
        return crate::user_types::convert(value, defined, conversion);
    }
    if let Some(cents) = crate::money::cents_of(&value)
        && matches!(target, SqlType::Numeric(_))
    {
        return convert(
            Value::Numeric(crate::money::to_numeric(cents)),
            target,
            conversion,
        );
    }
    if let SqlType::Dynamic(affinity) = target {
        return Ok(affinity.stored(storage_class_value(value)));
    }
    if let Some(converted) = crate::hstore::convert_to_json(&value, target) {
        return converted;
    }
    if conversion == Conversion::Explicit
        && !target.is_character()
        && let Some(text) = crate::citext::text_of(&value)
    {
        return parse_input(text, target);
    }
    if target.is_character() {
        let text = match value {
            Value::Text(text) => text,
            Value::Bpchar(text) if matches!(target, SqlType::Bpchar(_)) => text,
            Value::Bpchar(mut text) => {
                text.truncate(without_trailing_spaces(&text).len());
                text
            }
            Value::Boolean(flag) => flag.to_string(),
            Value::Bytea(bytes) => crate::bytea::to_text(&bytes)?,
            other => other.to_text().unwrap_or_default(),
        };
        return assign_string(text, target, conversion);
    }
    if let Some(converted) = crate::pg_catalog::convert_from(&value, target, conversion) {
        return converted;
    }
    if source.is_character() {
        return match (conversion, value) {
            (Conversion::Explicit, Value::Text(text)) => parse_input(&text, target),
            (Conversion::Explicit, Value::Bpchar(text)) => {
                parse_input(without_trailing_spaces(&text), target)
            }
            _ => Err(mismatch(source, target)),
        };
    }
    if target.is_datetime()
        && let Some(converted) = convert_datetime(&value, target)
    {
        return converted;
    }
    if let Some(converted) = convert_time(&value, target) {
        return converted;
    }
    match (target, &value) {
        (SqlType::Json, Value::Json(_))
        | (SqlType::Jsonb, Value::Jsonb(_))
        | (SqlType::Bytea, Value::Bytea(_))
        | (SqlType::Uuid, Value::Uuid(_)) => Ok(value),
        (SqlType::Json, Value::Jsonb(text)) => Ok(Value::Json(text.clone())),
        (SqlType::Jsonb, Value::Json(text)) => crate::json::normalize(text).map(Value::Jsonb),
        (SqlType::Numeric(modifier), _) if source.is_numeric() => {
            let exact = match &value {
                Value::Numeric(number) => number.clone(),
                Value::Real(number) if number.is_infinite() => exact_of_double(f64::from(*number))?,
                Value::Real(number) => Numeric::from_f64(f64::from(*number), 6)?,
                Value::Double(number) => exact_of_double(*number)?,
                other => Numeric::from_i64(other.as_integer().unwrap_or(0)),
            };
            numeric_value(exact, modifier)
        }
        (SqlType::SmallInt | SqlType::Integer | SqlType::BigInt, Value::Numeric(number)) => {
            if number.is_nan() || number.is_infinite() {
                let special = if number.is_nan() { "NaN" } else { "infinity" };
                return Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("cannot convert {special} to {}", target.name()),
                ));
            }
            match number
                .to_i128_rounded()
                .and_then(|value| i64::try_from(value).ok())
            {
                Some(value) => integer_value(value, target),
                None => Err(out_of_range(target)),
            }
        }
        (SqlType::Real | SqlType::Double, Value::Numeric(number)) => {
            let float = number.to_f64();
            if float.is_infinite() && !number.is_infinite() {
                return Err(float_overflow());
            }
            if target == SqlType::Real {
                real_value(float)
            } else {
                Ok(Value::Double(float))
            }
        }
        (SqlType::Boolean, Value::Boolean(_)) => Ok(value),
        (SqlType::Boolean, Value::Integer(number)) if conversion == Conversion::Explicit => {
            Ok(Value::Boolean(*number != 0))
        }
        (SqlType::Integer, Value::Boolean(flag)) if conversion == Conversion::Explicit => {
            Ok(Value::Integer(i32::from(*flag)))
        }
        (SqlType::SmallInt | SqlType::Integer | SqlType::BigInt, _) if source.is_numeric() => {
            match value.as_integer() {
                Some(number) => integer_value(number, target),
                None => rounded_to_integer(value.as_float().unwrap_or(f64::NAN), target),
            }
        }
        (SqlType::Real, _) if source.is_numeric() => match value {
            Value::Real(_) => Ok(value),
            _ => real_value(value.as_float().unwrap_or(f64::NAN)),
        },
        (SqlType::Double, _) if source.is_numeric() => {
            Ok(Value::Double(value.as_float().unwrap_or(f64::NAN)))
        }
        _ => Err(mismatch(source, target)),
    }
}

fn mismatch(source: SqlType, target: SqlType) -> SqlError {
    SqlError::new(
        SqlState::CANNOT_COERCE,
        format!("cannot cast type {} to {}", source.name(), target.name()),
    )
}

pub(crate) fn compare_floats(left: f64, right: f64) -> Ordering {
    match (left.is_nan(), right.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => left.partial_cmp(&right).unwrap_or(Ordering::Equal),
    }
}

pub(crate) fn comparable(left: SqlType, right: SqlType) -> bool {
    if left == SqlType::Json || right == SqlType::Json {
        return false;
    }
    if left.is_dynamic() || right.is_dynamic() {
        return true;
    }
    if let (SqlType::Array(left), SqlType::Array(right)) = (left, right) {
        return left.comparable(right);
    }
    if let SqlType::Defined(defined) = left {
        return crate::user_types::comparable(defined, right);
    }
    if let SqlType::Defined(defined) = right {
        return crate::user_types::comparable(defined, left);
    }
    let identifier =
        |sql_type: SqlType| matches!(sql_type, SqlType::Catalog(kind) if kind.is_identifier());
    if identifier(left) || identifier(right) {
        let numbered = |sql_type: SqlType| {
            identifier(sql_type)
                || matches!(
                    sql_type,
                    SqlType::SmallInt | SqlType::Integer | SqlType::BigInt
                )
        };
        return numbered(left) && numbered(right);
    }
    (left.is_numeric() && right.is_numeric())
        || (left.is_character() && right.is_character())
        || (left.is_datetime() && right.is_datetime())
        || left.without_modifier() == right.without_modifier()
}

fn time_tz_order(micros: i64, offset: i32) -> (i64, std::cmp::Reverse<i32>) {
    (
        datetime::time_tz_utc(micros, offset),
        std::cmp::Reverse(offset),
    )
}

fn instant(value: &Value, zoned: bool) -> i128 {
    let local = match value {
        Value::Date(days) if datetime::is_infinite_date(*days) => {
            return i128::from(datetime::date_to_timestamp(*days).unwrap_or_default());
        }
        Value::Timestamp(micros) | Value::TimestampTz(micros)
            if datetime::is_infinite_timestamp(*micros) =>
        {
            return i128::from(*micros);
        }
        Value::Date(days) => i128::from(*days) * i128::from(datetime::MICROS_PER_DAY),
        Value::Timestamp(micros) => i128::from(*micros),
        Value::TimestampTz(micros) => return i128::from(*micros),
        _ => 0,
    };
    if zoned {
        let clamped = i64::try_from(local).unwrap_or_default();
        local
            - i128::from(datetime::session_zone().offset_of_local(clamped))
                * i128::from(datetime::MICROS_PER_SECOND)
    } else {
        local
    }
}

fn is_exact_number(value: &Value) -> bool {
    matches!(
        value,
        Value::SmallInt(_) | Value::Integer(_) | Value::BigInt(_) | Value::Numeric(_)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SortDirection {
    pub(crate) descending: bool,
    pub(crate) nulls_first: bool,
}

impl SortDirection {
    pub(crate) fn of(item: &crate::ast::OrderItem) -> Self {
        Self {
            descending: item.descending,
            nulls_first: item.nulls_first.unwrap_or(item.descending),
        }
    }
}

pub(crate) fn encode_directions(directions: &[SortDirection]) -> String {
    directions
        .iter()
        .flat_map(|direction| {
            [
                if direction.descending { 'D' } else { 'A' },
                if direction.nulls_first { 'F' } else { 'L' },
            ]
        })
        .collect()
}

pub(crate) fn decode_directions(encoded: &str) -> Vec<SortDirection> {
    encoded
        .as_bytes()
        .chunks(2)
        .map(|pair| SortDirection {
            descending: pair.first() == Some(&b'D'),
            nulls_first: pair.get(1) == Some(&b'F'),
        })
        .collect()
}

pub(crate) fn compare_in_directions(
    directions: &[SortDirection],
    left: &[Value],
    right: &[Value],
) -> Ordering {
    for ((direction, left), right) in directions.iter().zip(left).zip(right) {
        let ordering = match (left.is_null(), right.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) if direction.nulls_first => Ordering::Less,
            (true, false) => Ordering::Greater,
            (false, true) if direction.nulls_first => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) if direction.descending => compare_values(left, right).reverse(),
            (false, false) => compare_values(left, right),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

pub(crate) fn compare_values(left: &Value, right: &Value) -> Ordering {
    match (left, right) {
        (Value::Oid(_) | Value::Reg(_), _) | (_, Value::Oid(_) | Value::Reg(_)) => {
            crate::pg_catalog::oid_number(left).cmp(&crate::pg_catalog::oid_number(right))
        }
        (Value::Boolean(a), Value::Boolean(b)) => a.cmp(b),
        (Value::Text(a), Value::Text(b)) | (Value::Json(a), Value::Json(b)) => {
            a.as_bytes().cmp(b.as_bytes())
        }
        (Value::Defined(_), Value::Text(_) | Value::Bpchar(_))
        | (Value::Text(_) | Value::Bpchar(_), Value::Defined(_)) => {
            crate::citext::compare_with_text(left, right)
        }
        (Value::Bpchar(_), _) | (_, Value::Bpchar(_)) => {
            match (left.character_text(), right.character_text()) {
                (Some(a), Some(b)) => a.as_bytes().cmp(b.as_bytes()),
                _ => Ordering::Equal,
            }
        }
        (Value::Bytea(a), Value::Bytea(b)) => a.cmp(b),
        (Value::Uuid(a), Value::Uuid(b)) => a.cmp(b),
        (Value::Time(a), Value::Time(b)) => a.cmp(b),
        (
            Value::TimeTz {
                micros: a,
                offset_seconds: a_offset,
            },
            Value::TimeTz {
                micros: b,
                offset_seconds: b_offset,
            },
        ) => time_tz_order(*a, *a_offset).cmp(&time_tz_order(*b, *b_offset)),
        (Value::Interval(a), Value::Interval(b)) => a.compare(*b),
        (Value::Array(a), Value::Array(b)) => crate::arrays::compare(a, b),
        (Value::Defined(a), Value::Defined(b)) => compare_defined(a, b),
        (Value::Jsonb(a), Value::Jsonb(b)) => crate::json::compare(a, b),
        (Value::Date(_) | Value::Timestamp(_) | Value::TimestampTz(_), _)
            if right.sql_type().is_some_and(SqlType::is_datetime) =>
        {
            let zoned =
                matches!(left, Value::TimestampTz(_)) || matches!(right, Value::TimestampTz(_));
            instant(left, zoned).cmp(&instant(right, zoned))
        }
        (Value::Numeric(_), _) | (_, Value::Numeric(_))
            if is_exact_number(left) && is_exact_number(right) =>
        {
            match (left.as_numeric(), right.as_numeric()) {
                (Some(a), Some(b)) => a.compare(&b),
                _ => Ordering::Equal,
            }
        }
        _ => {
            if let Some(ordering) = different_storage_classes(left, right) {
                return ordering;
            }
            if let Some(ordering) = exact_integer_and_real(left, right) {
                return ordering;
            }
            match (left.as_integer(), right.as_integer()) {
                (Some(a), Some(b)) => a.cmp(&b),
                _ => compare_floats(
                    left.as_float().unwrap_or(f64::NAN),
                    right.as_float().unwrap_or(f64::NAN),
                ),
            }
        }
    }
}

fn compare_defined(left: &DefinedValue, right: &DefinedValue) -> Ordering {
    match (left, right) {
        (DefinedValue::Extension(a), DefinedValue::Extension(b)) => {
            (a.type_oid, a.text.as_bytes()).cmp(&(b.type_oid, b.text.as_bytes()))
        }
        (DefinedValue::Extension(_), _) => Ordering::Greater,
        (_, DefinedValue::Extension(_)) => Ordering::Less,
        (DefinedValue::Contrib(a), DefinedValue::Contrib(b)) => crate::contrib_types::compare(a, b),
        (DefinedValue::Contrib(_), _) => Ordering::Greater,
        (_, DefinedValue::Contrib(_)) => Ordering::Less,
        (DefinedValue::Network(a), DefinedValue::Network(b)) => crate::network_types::compare(a, b),
        (DefinedValue::Network(_), _) => Ordering::Greater,
        (_, DefinedValue::Network(_)) => Ordering::Less,
        (DefinedValue::Money(a), DefinedValue::Money(b)) => a.cmp(b),
        (DefinedValue::Money(_), _) => Ordering::Greater,
        (_, DefinedValue::Money(_)) => Ordering::Less,
        (DefinedValue::Bits(a), DefinedValue::Bits(b)) => a.bits.as_bytes().cmp(b.bits.as_bytes()),
        (DefinedValue::Bits(_), _) => Ordering::Greater,
        (_, DefinedValue::Bits(_)) => Ordering::Less,
        (DefinedValue::Geometric(a), DefinedValue::Geometric(b)) => {
            crate::geometric_types::compare(a, b)
        }
        (DefinedValue::Geometric(_), _) => Ordering::Greater,
        (_, DefinedValue::Geometric(_)) => Ordering::Less,
        (DefinedValue::Multirange(a), DefinedValue::Multirange(b)) => {
            crate::ranges::multiranges::compare_multiranges(a, b)
        }
        (DefinedValue::Multirange(_), _) => Ordering::Greater,
        (_, DefinedValue::Multirange(_)) => Ordering::Less,
        (DefinedValue::Collated(a), DefinedValue::Collated(b)) => {
            crate::collations::compare_collated(a, b)
        }
        (DefinedValue::Collated(_), _) => Ordering::Greater,
        (_, DefinedValue::Collated(_)) => Ordering::Less,
        (DefinedValue::Enum(a), DefinedValue::Enum(b)) => {
            compare_floats(a.sort_order, b.sort_order)
        }
        (DefinedValue::Record(a), DefinedValue::Record(b)) => crate::records::compare(a, b),
        (DefinedValue::Range(a), DefinedValue::Range(b)) => crate::ranges::compare(a, b),
        (DefinedValue::Citext(a), DefinedValue::Citext(b)) => crate::citext::compare(a, b),
        (DefinedValue::Hstore(a), DefinedValue::Hstore(b)) => crate::hstore::compare(a, b),
        (DefinedValue::Vector(a), DefinedValue::Vector(b)) => crate::vector_type::compare(a, b),
        (DefinedValue::Geometry(a), DefinedValue::Geometry(b)) => {
            crate::geometry_type::compare(a, b)
        }
        (DefinedValue::Enum(_), _) => Ordering::Less,
        (_, DefinedValue::Enum(_)) => Ordering::Greater,
        (DefinedValue::Record(_), _) => Ordering::Less,
        (_, DefinedValue::Record(_)) => Ordering::Greater,
        (DefinedValue::Range(_), _) => Ordering::Less,
        (_, DefinedValue::Range(_)) => Ordering::Greater,
        (DefinedValue::Citext(_), _) => Ordering::Less,
        (_, DefinedValue::Citext(_)) => Ordering::Greater,
        (DefinedValue::Hstore(_), _) => Ordering::Less,
        (_, DefinedValue::Hstore(_)) => Ordering::Greater,
        (DefinedValue::TsVector(a), DefinedValue::TsVector(b))
        | (DefinedValue::TsQuery(a), DefinedValue::TsQuery(b))
        | (DefinedValue::JsonPath(a), DefinedValue::JsonPath(b))
        | (DefinedValue::RefCursor(a), DefinedValue::RefCursor(b)) => {
            a.as_bytes().cmp(b.as_bytes())
        }
        (DefinedValue::Vector(_), _) => Ordering::Less,
        (_, DefinedValue::Vector(_)) => Ordering::Greater,
        (DefinedValue::Geometry(_), _) => Ordering::Less,
        (_, DefinedValue::Geometry(_)) => Ordering::Greater,
        (DefinedValue::TsVector(_), _) => Ordering::Less,
        (_, DefinedValue::TsVector(_)) => Ordering::Greater,
        (DefinedValue::TsQuery(_), _) => Ordering::Less,
        (_, DefinedValue::TsQuery(_)) => Ordering::Greater,
        (DefinedValue::JsonPath(_), _) => Ordering::Less,
        (_, DefinedValue::JsonPath(_)) => Ordering::Greater,
    }
}

pub(crate) fn equality_key(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Defined(defined) => match defined.as_ref() {
            DefinedValue::Enum(label) => {
                out.push(15);
                out.extend_from_slice(&label.type_oid.to_le_bytes());
                out.extend_from_slice(&label.sort_order.to_bits().to_le_bytes());
            }
            DefinedValue::Record(record) => {
                out.push(16);
                out.extend_from_slice(&(record.fields.len() as u64).to_le_bytes());
                for field in &record.fields {
                    equality_key(out, field);
                }
            }
            DefinedValue::Range(range) => {
                out.push(17);
                crate::ranges::equality_key_of(out, range);
            }
            DefinedValue::Citext(text) => {
                let folded = crate::citext::fold(text);
                out.push(18);
                out.extend_from_slice(&(folded.len() as u64).to_le_bytes());
                out.extend_from_slice(folded.as_bytes());
            }
            DefinedValue::Money(cents) => {
                out.push(27);
                out.extend_from_slice(&cents.to_le_bytes());
            }
            DefinedValue::Collated(collated) => crate::collations::equality_key(out, collated),
            DefinedValue::Contrib(contrib) => crate::contrib_types::equality_key(out, contrib),
            DefinedValue::Extension(value) => {
                out.push(60);
                out.extend_from_slice(&value.type_oid.to_le_bytes());
                out.extend_from_slice(&(value.text.len() as u64).to_le_bytes());
                out.extend_from_slice(value.text.as_bytes());
            }
            DefinedValue::Multirange(multirange) => {
                out.push(30);
                crate::ranges::multiranges::equality_key_of(out, multirange);
            }
            DefinedValue::Geometric(geometric) => {
                let key = crate::geometric_types::equality_key(geometric);
                out.push(29);
                out.extend_from_slice(&(key.len() as u64).to_le_bytes());
                out.extend_from_slice(&key);
            }
            DefinedValue::Bits(bits) => {
                out.push(28);
                out.extend_from_slice(&(bits.bits.len() as u64).to_le_bytes());
                out.extend_from_slice(bits.bits.as_bytes());
            }
            DefinedValue::Network(network) => {
                let key = crate::network_types::ordered_key(network);
                out.push(26);
                out.extend_from_slice(&(key.len() as u64).to_le_bytes());
                out.extend_from_slice(&key);
            }
            DefinedValue::Geometry(ewkb) => {
                out.push(21);
                out.extend_from_slice(&(ewkb.len() as u64).to_le_bytes());
                out.extend_from_slice(ewkb);
            }
            DefinedValue::TsVector(text)
            | DefinedValue::TsQuery(text)
            | DefinedValue::JsonPath(text)
            | DefinedValue::RefCursor(text) => {
                out.push(match defined.as_ref() {
                    DefinedValue::TsVector(_) => 22,
                    DefinedValue::TsQuery(_) => 23,
                    DefinedValue::JsonPath(_) => 24,
                    _ => 25,
                });
                out.extend_from_slice(&(text.len() as u64).to_le_bytes());
                out.extend_from_slice(text.as_bytes());
            }
            DefinedValue::Vector(values) => {
                out.push(20);
                out.extend_from_slice(&(values.len() as u64).to_le_bytes());
                for value in values {
                    out.extend_from_slice(&value.to_bits().to_le_bytes());
                }
            }
            DefinedValue::Hstore(hstore) => {
                out.push(19);
                out.extend_from_slice(&(hstore.pairs().len() as u64).to_le_bytes());
                for (key, value) in hstore.pairs() {
                    out.extend_from_slice(&(key.len() as u64).to_le_bytes());
                    out.extend_from_slice(key.as_bytes());
                    match value {
                        Some(value) => {
                            out.push(1);
                            out.extend_from_slice(&(value.len() as u64).to_le_bytes());
                            out.extend_from_slice(value.as_bytes());
                        }
                        None => out.push(0),
                    }
                }
            }
        },
        Value::Null => out.push(0),
        Value::Boolean(flag) => {
            out.push(1);
            out.push(u8::from(*flag));
        }
        Value::Text(_) | Value::Bpchar(_) => {
            let text = value.character_text().unwrap_or_default();
            out.push(2);
            out.extend_from_slice(&(text.len() as u64).to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        Value::Bytea(bytes) => {
            out.push(10);
            out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            out.extend_from_slice(bytes);
        }
        Value::Uuid(bytes) => {
            out.push(11);
            out.extend_from_slice(bytes);
        }
        Value::Time(micros) => {
            out.push(12);
            out.extend_from_slice(&micros.to_le_bytes());
        }
        Value::TimeTz {
            micros,
            offset_seconds,
        } => {
            out.push(13);
            out.extend_from_slice(&datetime::time_tz_utc(*micros, *offset_seconds).to_le_bytes());
            out.extend_from_slice(&offset_seconds.to_le_bytes());
        }
        Value::Interval(interval) => {
            out.push(14);
            out.extend_from_slice(&interval.span().to_le_bytes());
        }
        Value::SmallInt(_) | Value::Integer(_) | Value::BigInt(_) => {
            out.push(3);
            out.extend_from_slice(&value.as_integer().unwrap_or(0).to_le_bytes());
        }
        Value::Oid(_) | Value::Reg(_) => {
            out.push(3);
            out.extend_from_slice(
                &crate::pg_catalog::oid_number(value)
                    .unwrap_or(0)
                    .to_le_bytes(),
            );
        }
        Value::Real(_) | Value::Double(_) => {
            let number = value.as_float().unwrap_or(f64::NAN);
            if number.is_nan() {
                out.push(4);
            } else if number.fract() == 0.0 && number.abs() < 9.0e18 {
                out.push(3);
                out.extend_from_slice(&(number as i64).to_le_bytes());
            } else {
                out.push(5);
                out.extend_from_slice(&number.to_bits().to_le_bytes());
            }
        }
        Value::Numeric(number) => {
            if number.is_nan() {
                out.push(4);
            } else if let Some(whole) = number
                .integral_value()
                .and_then(|whole| i64::try_from(whole).ok())
            {
                out.push(3);
                out.extend_from_slice(&whole.to_le_bytes());
            } else if let Some(double) = number.exact_double() {
                equality_key(out, &Value::Double(double));
            } else {
                let text = number.equality_text();
                out.push(6);
                out.extend_from_slice(&(text.len() as u64).to_le_bytes());
                out.extend_from_slice(text.as_bytes());
            }
        }
        Value::Date(_) | Value::Timestamp(_) => {
            out.push(7);
            out.extend_from_slice(&instant(value, false).to_le_bytes());
        }
        Value::TimestampTz(micros) => {
            out.push(8);
            out.extend_from_slice(&micros.to_le_bytes());
        }
        Value::Json(text) => {
            out.push(9);
            out.extend_from_slice(&(text.len() as u64).to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        Value::Array(array) => crate::arrays::equality_key_of(out, array),
        Value::Jsonb(text) => {
            let comparable = crate::json::comparable(text);
            out.push(9);
            out.extend_from_slice(&(comparable.len() as u64).to_le_bytes());
            out.extend_from_slice(comparable.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Conversion, SqlType, Value, convert, parse_input};

    #[test]
    fn a_value_stays_four_words_with_the_new_types() {
        assert!(std::mem::size_of::<Value>() <= 32);
        assert!(std::mem::size_of::<SqlType>() <= 12);
    }

    #[test]
    fn floats_print_like_postgresql() {
        let cases = [
            (Value::Double(1.5), "1.5"),
            (Value::Double(1e15), "1e+15"),
            (Value::Double(123456789012345.0), "123456789012345"),
            (Value::Double(0.0001), "0.0001"),
            (Value::Double(0.00001), "1e-05"),
            (Value::Double(-2.5e-10), "-2.5e-10"),
            (Value::Double(100.0), "100"),
            (Value::Double(f64::NAN), "NaN"),
            (Value::Double(f64::NEG_INFINITY), "-Infinity"),
            (Value::Double(-0.0), "-0"),
            (Value::Double(0.1 + 0.2), "0.30000000000000004"),
            (Value::Real(1e6), "1e+06"),
            (Value::Real(123456.0), "123456"),
            (Value::Real(0.1), "0.1"),
        ];
        for (value, text) in cases {
            assert_eq!(value.to_text().as_deref(), Some(text), "{value:?}");
        }
    }

    #[test]
    fn input_follows_postgresql_rules() {
        assert_eq!(
            parse_input(" 42 ", SqlType::Integer),
            Ok(Value::Integer(42))
        );
        assert_eq!(
            parse_input("40000", SqlType::SmallInt)
                .expect_err("range")
                .message(),
            "value \"40000\" is out of range for type smallint"
        );
        assert_eq!(
            parse_input("4x", SqlType::Integer)
                .expect_err("syntax")
                .message(),
            "invalid input syntax for type integer: \"4x\""
        );
        assert_eq!(
            parse_input("YES", SqlType::Boolean),
            Ok(Value::Boolean(true))
        );
        assert_eq!(
            parse_input("f", SqlType::Boolean),
            Ok(Value::Boolean(false))
        );
        assert_eq!(
            parse_input("-Infinity", SqlType::Double),
            Ok(Value::Double(f64::NEG_INFINITY))
        );
        assert!(parse_input("1e400", SqlType::Double).is_err());
    }

    #[test]
    fn conversions_round_and_check_ranges() {
        assert_eq!(
            convert(Value::Double(2.5), SqlType::Integer, Conversion::Assignment),
            Ok(Value::Integer(2))
        );
        assert_eq!(
            convert(Value::Double(3.5), SqlType::Integer, Conversion::Assignment),
            Ok(Value::Integer(4))
        );
        assert_eq!(
            convert(
                Value::BigInt(1 << 40),
                SqlType::Integer,
                Conversion::Assignment
            )
            .expect_err("range")
            .message(),
            "integer out of range"
        );
        assert_eq!(
            convert(
                Value::Text("abcdef".into()),
                SqlType::Varchar(Some(3)),
                Conversion::Explicit
            ),
            Ok(Value::Text("abc".into()))
        );
        assert_eq!(
            convert(
                Value::Text("ab   ".into()),
                SqlType::Varchar(Some(3)),
                Conversion::Assignment
            ),
            Ok(Value::Text("ab ".into()))
        );
        assert!(
            convert(
                Value::Text("abcd".into()),
                SqlType::Varchar(Some(3)),
                Conversion::Assignment
            )
            .is_err()
        );
        assert!(
            convert(
                Value::Double(f64::NAN),
                SqlType::BigInt,
                Conversion::Explicit
            )
            .is_err()
        );
    }
}
