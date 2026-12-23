//! Operators built into PostgreSQL that EggDB has too, under the object identifiers its catalog
//! gives them: `pg_operator` lists them, and `pg_constraint.conexclop` names them.

use super::oids::type_oid;
use crate::types::{DefinedKind, SqlType};

const BOOL: u32 = 16;
const BYTEA: u32 = 17;
const NAME: u32 = 19;
const INT8: u32 = 20;
const INT2: u32 = 21;
const INT4: u32 = 23;
const TEXT: u32 = 25;
const OID: u32 = 26;
const JSON: u32 = 114;
const POINT: u32 = 600;
const BOX: u32 = 603;
const POLYGON: u32 = 604;
const FLOAT4: u32 = 700;
const FLOAT8: u32 = 701;
const CIRCLE: u32 = 718;
const MONEY: u32 = 790;
const MACADDR: u32 = 829;
const INET: u32 = 869;
const TEXTS: u32 = 1009;
const BPCHAR: u32 = 1042;
const DATE: u32 = 1082;
const TIME: u32 = 1083;
const TIMESTAMP: u32 = 1114;
const TIMESTAMPTZ: u32 = 1184;
const INTERVAL: u32 = 1186;
const TIMETZ: u32 = 1266;
const BIT: u32 = 1560;
const VARBIT: u32 = 1562;
const NUMERIC: u32 = 1700;
const RECORD: u32 = 2249;
const ANYARRAY: u32 = 2277;
const ANYELEMENT: u32 = 2283;
const UUID: u32 = 2950;
const ANYENUM: u32 = 3500;
const TSVECTOR: u32 = 3614;
const TSQUERY: u32 = 3615;
const JSONB: u32 = 3802;
const ANYRANGE: u32 = 3831;
const ANYMULTIRANGE: u32 = 4537;
const VARCHAR: u32 = 1043;
const CIDR: u32 = 650;
const MULTIRANGES: [u32; 6] = [4451, 4532, 4533, 4534, 4535, 4536];

const COMPARISONS: [&str; 6] = ["=", "<>", "<", ">", "<=", ">="];

const COMPARED: [(u32, [u32; 6]); 31] = [
    (BOOL, [91, 85, 58, 59, 1694, 1695]),
    (BYTEA, [1955, 1956, 1957, 1959, 1958, 1960]),
    (NAME, [93, 643, 660, 662, 661, 663]),
    (INT8, [410, 411, 412, 413, 414, 415]),
    (INT2, [94, 519, 95, 520, 522, 524]),
    (INT4, [96, 518, 97, 521, 523, 525]),
    (TEXT, [98, 531, 664, 666, 665, 667]),
    (OID, [607, 608, 609, 610, 611, 612]),
    (FLOAT4, [620, 621, 622, 623, 624, 625]),
    (FLOAT8, [670, 671, 672, 674, 673, 675]),
    (MONEY, [900, 901, 902, 903, 904, 905]),
    (MACADDR, [1220, 1221, 1222, 1224, 1223, 1225]),
    (INET, [1201, 1202, 1203, 1205, 1204, 1206]),
    (BPCHAR, [1054, 1057, 1058, 1060, 1059, 1061]),
    (DATE, [1093, 1094, 1095, 1097, 1096, 1098]),
    (TIME, [1108, 1109, 1110, 1112, 1111, 1113]),
    (TIMESTAMP, [2060, 2061, 2062, 2064, 2063, 2065]),
    (TIMESTAMPTZ, [1320, 1321, 1322, 1324, 1323, 1325]),
    (INTERVAL, [1330, 1331, 1332, 1334, 1333, 1335]),
    (TIMETZ, [1550, 1551, 1552, 1554, 1553, 1555]),
    (BIT, [1784, 1785, 1786, 1787, 1788, 1789]),
    (VARBIT, [1804, 1805, 1806, 1807, 1808, 1809]),
    (NUMERIC, [1752, 1753, 1754, 1756, 1755, 1757]),
    (RECORD, [2988, 2989, 2990, 2991, 2992, 2993]),
    (ANYARRAY, [1070, 1071, 1072, 1073, 1074, 1075]),
    (UUID, [2972, 2973, 2974, 2975, 2976, 2977]),
    (ANYENUM, [3516, 3517, 3518, 3519, 3520, 3521]),
    (TSVECTOR, [3629, 3630, 3627, 3632, 3628, 3631]),
    (JSONB, [3240, 3241, 3242, 3243, 3244, 3245]),
    (ANYRANGE, [3882, 3883, 3884, 3887, 3885, 3886]),
    (ANYMULTIRANGE, [2860, 2861, 2862, 2865, 2863, 2864]),
];

const OTHERS: [(u32, &str, u32, u32, u32); 96] = [
    (439, "%", INT8, INT8, INT8),
    (491, "~=", POLYGON, POLYGON, BOOL),
    (492, "&&", POLYGON, POLYGON, BOOL),
    (499, "~=", BOX, BOX, BOOL),
    (500, "&&", BOX, BOX, BOOL),
    (503, "=", BOX, BOX, BOOL),
    (510, "~=", POINT, POINT, BOOL),
    (514, "*", INT4, INT4, INT4),
    (526, "*", INT2, INT2, INT2),
    (527, "/", INT2, INT2, INT2),
    (528, "/", INT4, INT4, INT4),
    (529, "%", INT2, INT2, INT2),
    (530, "%", INT4, INT4, INT4),
    (550, "+", INT2, INT2, INT2),
    (551, "+", INT4, INT4, INT4),
    (554, "-", INT2, INT2, INT2),
    (555, "-", INT4, INT4, INT4),
    (586, "+", FLOAT4, FLOAT4, FLOAT4),
    (587, "-", FLOAT4, FLOAT4, FLOAT4),
    (588, "/", FLOAT4, FLOAT4, FLOAT4),
    (589, "*", FLOAT4, FLOAT4, FLOAT4),
    (591, "+", FLOAT8, FLOAT8, FLOAT8),
    (592, "-", FLOAT8, FLOAT8, FLOAT8),
    (593, "/", FLOAT8, FLOAT8, FLOAT8),
    (594, "*", FLOAT8, FLOAT8, FLOAT8),
    (641, "~", TEXT, TEXT, BOOL),
    (642, "!~", TEXT, TEXT, BOOL),
    (654, "||", TEXT, TEXT, TEXT),
    (684, "+", INT8, INT8, INT8),
    (685, "-", INT8, INT8, INT8),
    (686, "*", INT8, INT8, INT8),
    (687, "/", INT8, INT8, INT8),
    (931, "<<", INET, INET, BOOL),
    (932, "<<=", INET, INET, BOOL),
    (933, ">>", INET, INET, BOOL),
    (934, ">>=", INET, INET, BOOL),
    (1099, "-", DATE, DATE, INT4),
    (1100, "+", DATE, INT4, DATE),
    (1101, "-", DATE, INT4, DATE),
    (1209, "~~", TEXT, TEXT, BOOL),
    (1210, "!~~", TEXT, TEXT, BOOL),
    (1228, "~*", TEXT, TEXT, BOOL),
    (1229, "!~*", TEXT, TEXT, BOOL),
    (1327, "+", TIMESTAMPTZ, INTERVAL, TIMESTAMPTZ),
    (1328, "-", TIMESTAMPTZ, TIMESTAMPTZ, INTERVAL),
    (1329, "-", TIMESTAMPTZ, INTERVAL, TIMESTAMPTZ),
    (1500, "=", CIRCLE, CIRCLE, BOOL),
    (1512, "~=", CIRCLE, CIRCLE, BOOL),
    (1513, "&&", CIRCLE, CIRCLE, BOOL),
    (1627, "~~*", TEXT, TEXT, BOOL),
    (1628, "!~~*", TEXT, TEXT, BOOL),
    (1758, "+", NUMERIC, NUMERIC, NUMERIC),
    (1759, "-", NUMERIC, NUMERIC, NUMERIC),
    (1760, "*", NUMERIC, NUMERIC, NUMERIC),
    (1761, "/", NUMERIC, NUMERIC, NUMERIC),
    (1762, "%", NUMERIC, NUMERIC, NUMERIC),
    (2066, "+", TIMESTAMP, INTERVAL, TIMESTAMP),
    (2067, "-", TIMESTAMP, TIMESTAMP, INTERVAL),
    (2068, "-", TIMESTAMP, INTERVAL, TIMESTAMP),
    (2750, "&&", ANYARRAY, ANYARRAY, BOOL),
    (2751, "@>", ANYARRAY, ANYARRAY, BOOL),
    (2752, "<@", ANYARRAY, ANYARRAY, BOOL),
    (2868, "&&", ANYMULTIRANGE, ANYMULTIRANGE, BOOL),
    (2871, "@>", ANYMULTIRANGE, ANYMULTIRANGE, BOOL),
    (2874, "<@", ANYMULTIRANGE, ANYMULTIRANGE, BOOL),
    (3211, "->", JSONB, TEXT, JSONB),
    (3212, "->", JSONB, INT4, JSONB),
    (3246, "@>", JSONB, JSONB, BOOL),
    (3247, "?", JSONB, TEXT, BOOL),
    (3248, "?|", JSONB, TEXTS, BOOL),
    (3249, "?&", JSONB, TEXTS, BOOL),
    (3250, "<@", JSONB, JSONB, BOOL),
    (3284, "||", JSONB, JSONB, JSONB),
    (3477, "->>", JSONB, TEXT, TEXT),
    (3481, "->>", JSONB, INT4, TEXT),
    (3552, "&&", INET, INET, BOOL),
    (3636, "@@", TSVECTOR, TSQUERY, BOOL),
    (3877, "^@", TEXT, TEXT, BOOL),
    (3888, "&&", ANYRANGE, ANYRANGE, BOOL),
    (3889, "@>", ANYRANGE, ANYELEMENT, BOOL),
    (3890, "@>", ANYRANGE, ANYRANGE, BOOL),
    (3891, "<@", ANYELEMENT, ANYRANGE, BOOL),
    (3892, "<@", ANYRANGE, ANYRANGE, BOOL),
    (3893, "<<", ANYRANGE, ANYRANGE, BOOL),
    (3894, ">>", ANYRANGE, ANYRANGE, BOOL),
    (3895, "&<", ANYRANGE, ANYRANGE, BOOL),
    (3896, "&>", ANYRANGE, ANYRANGE, BOOL),
    (3897, "-|-", ANYRANGE, ANYRANGE, BOOL),
    (3898, "+", ANYRANGE, ANYRANGE, ANYRANGE),
    (3899, "-", ANYRANGE, ANYRANGE, ANYRANGE),
    (3900, "*", ANYRANGE, ANYRANGE, ANYRANGE),
    (3962, "->", JSON, TEXT, JSON),
    (3963, "->>", JSON, TEXT, TEXT),
    (3964, "->", JSON, INT4, JSON),
    (3965, "->>", JSON, INT4, TEXT),
    (4198, "-|-", ANYMULTIRANGE, ANYMULTIRANGE, BOOL),
];

pub(super) struct BuiltinOperator {
    pub(super) oid: u32,
    pub(super) name: &'static str,
    pub(super) left: u32,
    pub(super) right: u32,
    pub(super) result: u32,
}

pub(super) fn builtin() -> impl Iterator<Item = BuiltinOperator> {
    let comparisons = COMPARED.iter().flat_map(|&(compared, operators)| {
        COMPARISONS.into_iter().zip(operators).map(move |(name, oid)| BuiltinOperator {
            oid,
            name,
            left: compared,
            right: compared,
            result: BOOL,
        })
    });
    let others = OTHERS.iter().map(|&(oid, name, left, right, result)| BuiltinOperator {
        oid,
        name,
        left,
        right,
        result,
    });
    comparisons.chain(others)
}

/// The operator `name` between two values of `sql_type`.
pub(super) fn comparing(name: &str, sql_type: SqlType) -> Option<u32> {
    let name = if name == "!=" { "<>" } else { name };
    let compared = compared_as(sql_type);
    builtin()
        .find(|operator| operator.name == name && operator.left == compared && operator.right == compared)
        .map(|operator| operator.oid)
}

fn compared_as(sql_type: SqlType) -> u32 {
    match sql_type {
        SqlType::Array(_) => ANYARRAY,
        SqlType::Defined(defined) => match defined.kind {
            DefinedKind::Enum => ANYENUM,
            DefinedKind::Composite => RECORD,
            DefinedKind::Range if MULTIRANGES.contains(&type_oid(sql_type)) => ANYMULTIRANGE,
            DefinedKind::Range => ANYRANGE,
            DefinedKind::Domain | DefinedKind::Base => plain(type_oid(sql_type)),
        },
        _ => plain(type_oid(sql_type)),
    }
}

/// The operator `name` between two values of the type `type_oid` itself.
pub(super) fn between(name: &str, type_oid: u32) -> Option<u32> {
    builtin()
        .find(|operator| operator.name == name && operator.left == type_oid && operator.right == type_oid)
        .map(|operator| operator.oid)
}

/// The type whose operators values of the type `oid` use.
pub(super) fn plain(oid: u32) -> u32 {
    match oid {
        VARCHAR => TEXT,
        CIDR => INET,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::{builtin, comparing};
    use crate::types::SqlType;
    use std::collections::HashSet;

    #[test]
    fn every_operator_has_a_number_and_operands_of_its_own() {
        let numbers: HashSet<u32> = builtin().map(|operator| operator.oid).collect();
        let operands: HashSet<(&str, u32, u32)> =
            builtin().map(|operator| (operator.name, operator.left, operator.right)).collect();
        assert_eq!(numbers.len(), builtin().count());
        assert_eq!(operands.len(), builtin().count());
    }

    #[test]
    fn a_varchar_is_compared_as_text() {
        assert_eq!(comparing("=", SqlType::Integer), Some(96));
        assert_eq!(comparing("=", SqlType::Varchar(Some(10))), Some(98));
        assert_eq!(comparing("!=", SqlType::Text), Some(531));
        assert_eq!(comparing("&&", SqlType::Integer), None);
    }
}
