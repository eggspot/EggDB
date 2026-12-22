//! `CREATE AGGREGATE` (#360): aggregates made from a state function, a state type, an initial
//! condition and a final function, as PostgreSQL defines them. A call is rewritten, when a
//! statement is prepared, into one `array_agg` per argument wrapped in a fold that runs the
//! state function over the collected rows and then the final function, so grouping, `FILTER`
//! and the rest of the aggregate machinery work unchanged. State and final functions may be
//! user routines or built-in functions, PostgreSQL's internal names such as `int4pl` and
//! `float8larger` included. Aggregates overload by the number and the types of their arguments: a
//! call carries every overload of its arity and picks one by the types of the values it gets.
//! With `OVER`, the same functions run over each row's frame, through the inverse function of the
//! moving-aggregate mode where the frame's start moves.

use crate::ast::{AggregateFunction, BinaryOperator, Expr, ExprKind, Literal};
use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::Evaluator;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::{SqlType, Value};
use crate::user_expressions::{Overload, best_overload};

pub(crate) const AGGREGATE_SPACE: u8 = 0x27;
const RECORD_VERSION: u8 = 1;
/// The internal function a user aggregate call becomes.
pub(crate) const FOLD_FUNCTION: &str = "*user_aggregate*";
const FOLD_HEADER: usize = 2;

/// A user aggregate as `CREATE AGGREGATE` gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AggregateDefinition {
    pub(crate) name: String,
    pub(crate) argument_types: Vec<String>,
    pub(crate) direct_arguments: usize,
    pub(crate) options: Vec<(String, String)>,
}

impl AggregateDefinition {
    pub(crate) fn option(&self, name: &str) -> Option<&str> {
        self.options.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    fn state_function(&self) -> SqlResult<&str> {
        self.option("sfunc").ok_or_else(|| {
            SqlError::new(SqlState::INVALID_FUNCTION_DEFINITION, "aggregate sfunc must be specified")
        })
    }

    fn state_type(&self) -> SqlResult<&str> {
        self.option("stype").ok_or_else(|| {
            SqlError::new(SqlState::INVALID_FUNCTION_DEFINITION, "aggregate stype must be specified")
        })
    }
}

fn prefix() -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(AGGREGATE_SPACE);
    key
}

fn key(name: &str, arguments: usize) -> Vec<u8> {
    let mut key = prefix();
    key.extend_from_slice(name.to_lowercase().as_bytes());
    key.push(0);
    key.extend_from_slice(&u16::try_from(arguments).unwrap_or(u16::MAX).to_be_bytes());
    key
}

fn argument_oid(written: &str) -> u32 {
    match crate::pg_objects::type_oid_named(written) {
        0 => written
            .split_once(char::is_whitespace)
            .map_or(0, |(_, sql_type)| crate::pg_objects::type_oid_named(sql_type.trim_start())),
        oid => oid,
    }
}

/// The type OIDs of argument types written as `CREATE AGGREGATE` takes them, names included.
pub(crate) fn signature(argument_types: &[String]) -> Vec<u32> {
    argument_types.iter().map(|written| argument_oid(written)).collect()
}

fn overload_key(definition: &AggregateDefinition) -> Vec<u8> {
    let mut key = key(&definition.name, definition.argument_types.len());
    for oid in signature(&definition.argument_types) {
        key.extend_from_slice(&oid.to_be_bytes());
    }
    key
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&u32::try_from(text.len()).unwrap_or(u32::MAX).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn encode(definition: &AggregateDefinition) -> Vec<u8> {
    let mut out = vec![RECORD_VERSION];
    put_text(&mut out, &definition.name);
    out.extend_from_slice(&(definition.direct_arguments as u32).to_be_bytes());
    out.extend_from_slice(&(definition.argument_types.len() as u32).to_be_bytes());
    for argument in &definition.argument_types {
        put_text(&mut out, argument);
    }
    out.extend_from_slice(&(definition.options.len() as u32).to_be_bytes());
    for (option, value) in &definition.options {
        put_text(&mut out, option);
        put_text(&mut out, value);
    }
    out
}

struct Reader<'b> {
    bytes: &'b [u8],
    at: usize,
}

impl Reader<'_> {
    fn number(&mut self) -> SqlResult<u32> {
        let four = self
            .bytes
            .get(self.at..self.at + 4)
            .and_then(|four| <[u8; 4]>::try_from(four).ok())
            .ok_or_else(damaged)?;
        self.at += 4;
        Ok(u32::from_be_bytes(four))
    }

    fn text(&mut self) -> SqlResult<String> {
        let length = self.number()? as usize;
        let bytes = self.bytes.get(self.at..self.at.saturating_add(length)).ok_or_else(damaged)?;
        self.at += length;
        String::from_utf8(bytes.to_vec()).map_err(|_| damaged())
    }

    fn count(&mut self) -> SqlResult<usize> {
        let count = self.number()? as usize;
        if count > self.bytes.len() {
            return Err(damaged());
        }
        Ok(count)
    }
}

fn damaged() -> SqlError {
    crate::encoding::corrupt("aggregate definition")
}

fn decode(bytes: &[u8]) -> SqlResult<AggregateDefinition> {
    if bytes.first() != Some(&RECORD_VERSION) {
        return Err(damaged());
    }
    let mut reader = Reader { bytes, at: 1 };
    let name = reader.text()?;
    let direct_arguments = reader.number()? as usize;
    let argument_count = reader.count()?;
    let argument_types = (0..argument_count).map(|_| reader.text()).collect::<SqlResult<Vec<String>>>()?;
    let option_count = reader.count()?;
    let options = (0..option_count)
        .map(|_| Ok((reader.text()?, reader.text()?)))
        .collect::<SqlResult<Vec<(String, String)>>>()?;
    Ok(AggregateDefinition {
        name,
        argument_types,
        direct_arguments,
        options,
    })
}

type StoredAggregate = (Vec<u8>, AggregateDefinition);

fn stored_under(reader: &dyn KeyValueRead, start: &[u8]) -> SqlResult<Vec<StoredAggregate>> {
    let mut found = Vec::new();
    reader.scan(start, &prefix_end(start), ScanDirection::Forward, &mut |key, value| {
        found.push((key.to_vec(), decode(value)?));
        Ok(true)
    })?;
    Ok(found)
}

/// The user aggregates `name` that take `arguments` arguments.
pub(crate) fn overloads(
    reader: &dyn KeyValueRead,
    name: &str,
    arguments: usize,
) -> SqlResult<Vec<AggregateDefinition>> {
    let base = name.strip_prefix("public.").unwrap_or(name);
    let found = stored_under(reader, &key(base, arguments))?;
    Ok(found.into_iter().map(|(_, definition)| definition).collect())
}

/// Every user aggregate.
pub(crate) fn every(reader: &dyn KeyValueRead) -> SqlResult<Vec<AggregateDefinition>> {
    let found = stored_under(reader, &prefix())?;
    Ok(found.into_iter().map(|(_, definition)| definition).collect())
}

fn check_moving_mode(definition: &AggregateDefinition) -> SqlResult<()> {
    let refused = |message: &str| Err(SqlError::new(SqlState::INVALID_FUNCTION_DEFINITION, message));
    let given = |option: &str| definition.option(option).is_some();
    if given("mstype") {
        if !given("msfunc") {
            return refused("aggregate msfunc must be specified when mstype is specified");
        }
        if !given("minvfunc") {
            return refused("aggregate minvfunc must be specified when mstype is specified");
        }
        return Ok(());
    }
    for option in ["msfunc", "minvfunc", "mfinalfunc", "minitcond"] {
        if given(option) {
            return refused(&format!("aggregate {option} must not be specified without mstype"));
        }
    }
    Ok(())
}

/// Stores `definition`, replacing one of the same name and argument types only with
/// `or_replace`.
pub(crate) fn create(writer: &mut dyn KeyValueWrite, definition: &AggregateDefinition, or_replace: bool) -> SqlResult<()> {
    definition.state_function()?;
    definition.state_type()?;
    check_moving_mode(definition)?;
    let types = signature(&definition.argument_types);
    let same = stored_under(&*writer, &key(&definition.name, types.len()))?
        .into_iter()
        .find(|(_, known)| signature(&known.argument_types) == types);
    if let Some((stored, _)) = same {
        if !or_replace {
            return Err(SqlError::new(
                SqlState::DUPLICATE_FUNCTION,
                format!(
                    "function \"{}\" already exists with the same argument types",
                    definition.name
                ),
            ));
        }
        writer.delete(&stored)?;
    }
    writer.put(&overload_key(definition), &encode(definition))
}

/// Drops the aggregate `name` of these argument types, or the only one of that name with
/// `None`.
pub(crate) fn drop(
    writer: &mut dyn KeyValueWrite,
    name: &str,
    arguments: Option<&[String]>,
    if_exists: bool,
) -> SqlResult<bool> {
    let mut start = prefix();
    start.extend_from_slice(name.to_lowercase().as_bytes());
    start.push(0);
    let mut found = stored_under(&*writer, &start)?;
    if let Some(arguments) = arguments {
        let types = signature(arguments);
        found.retain(|(_, known)| signature(&known.argument_types) == types);
    }
    if found.len() > 1 {
        return Err(SqlError::new(
            SqlState::AMBIGUOUS_FUNCTION,
            format!("aggregate name \"{name}\" is not unique"),
        )
        .with_hint("Specify the argument list to select the aggregate unambiguously."));
    }
    let Some((stored, _)) = found.pop() else {
        if if_exists {
            return Ok(false);
        }
        return Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("aggregate {name} does not exist"),
        ));
    };
    writer.delete(&stored)
}

fn literal(text: &str, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Literal(Literal::String(text.to_owned())),
        position,
    }
}

/// One function of an aggregate: its name, whether it is a user routine, and whether it is
/// strict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Step {
    pub(crate) name: String,
    pub(crate) routine: bool,
    pub(crate) strict: bool,
}

/// How an aggregate runs over rows: plainly, or in the moving-aggregate mode that also takes
/// rows out again.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Run {
    state: Step,
    inverse: Option<Step>,
    initial: Option<String>,
    state_type: String,
    finish: Option<Step>,
    finish_extra: bool,
}

/// An aggregate ready to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    arguments: Vec<u32>,
    plain: Run,
    moving: Option<Run>,
}

fn is_built_in_strict(name: &str) -> bool {
    !matches!(
        crate::schemas::base_name(name),
        "array_append" | "array_prepend" | "array_cat" | "concat" | "concat_ws" | "coalesce" | "greatest" | "least"
    )
}

/// The plan of `definition`; `routine_strictness` answers whether a function name is a user
/// routine and, if so, whether that is strict.
pub(crate) fn plan(
    definition: &AggregateDefinition,
    routine_strictness: &mut dyn FnMut(&str) -> SqlResult<Option<bool>>,
) -> SqlResult<Plan> {
    let mut step = |name: &str| -> SqlResult<Step> {
        let routine = routine_strictness(name)?;
        Ok(Step {
            name: name.to_owned(),
            routine: routine.is_some(),
            strict: routine.unwrap_or_else(|| is_built_in_strict(name)),
        })
    };
    let given = |option: &str| definition.option(option).filter(|name| !name.is_empty());
    let plain = Run {
        state: step(definition.state_function()?)?,
        inverse: None,
        initial: definition.option("initcond").map(str::to_owned),
        state_type: definition.state_type()?.to_owned(),
        finish: given("finalfunc").map(&mut step).transpose()?,
        finish_extra: definition.option("finalfunc_extra").is_some(),
    };
    let moving = match (given("msfunc"), given("minvfunc"), given("mstype")) {
        (Some(state), Some(inverse), Some(state_type)) => Some(Run {
            state: step(state)?,
            inverse: Some(step(inverse)?),
            initial: definition.option("minitcond").map(str::to_owned),
            state_type: state_type.to_owned(),
            finish: given("mfinalfunc").map(&mut step).transpose()?,
            finish_extra: definition.option("mfinalfunc_extra").is_some(),
        }),
        _ => None,
    };
    Ok(Plan {
        arguments: signature(&definition.argument_types),
        plain,
        moving,
    })
}

fn pack_text(out: &mut String, text: &str) {
    out.push_str(&text.len().to_string());
    out.push(':');
    out.push_str(text);
}

fn pack_optional(out: &mut String, text: Option<&str>) {
    match text {
        Some(text) => {
            out.push('+');
            pack_text(out, text);
        }
        None => out.push('-'),
    }
}

fn pack_step(out: &mut String, step: Option<&Step>) {
    pack_optional(out, step.map(|step| step.name.as_str()));
    if let Some(step) = step {
        out.push(if step.routine { 'r' } else { 'b' });
        out.push(if step.strict { 's' } else { 'c' });
    }
}

fn pack_run(out: &mut String, run: &Run) {
    pack_step(out, Some(&run.state));
    pack_step(out, run.inverse.as_ref());
    pack_optional(out, run.initial.as_deref());
    pack_text(out, &run.state_type);
    pack_step(out, run.finish.as_ref());
    out.push(if run.finish_extra { 'x' } else { 'p' });
}

/// `plans` as the text a rewritten call carries.
pub(crate) fn packed(plans: &[Plan]) -> String {
    let mut out = String::new();
    pack_text(&mut out, &plans.len().to_string());
    for plan in plans {
        let arguments: Vec<String> = plan.arguments.iter().map(u32::to_string).collect();
        pack_text(&mut out, &arguments.join(","));
        pack_run(&mut out, &plan.plain);
        match &plan.moving {
            Some(moving) => {
                out.push('m');
                pack_run(&mut out, moving);
            }
            None => out.push('n'),
        }
    }
    out
}

struct Unpacking<'t>(&'t str);

fn lost_parts() -> SqlError {
    SqlError::new(SqlState::INTERNAL_ERROR, "a user aggregate call lost its parts")
}

impl<'t> Unpacking<'t> {
    fn mark(&mut self) -> SqlResult<char> {
        let mut rest = self.0.chars();
        let mark = rest.next().ok_or_else(lost_parts)?;
        self.0 = rest.as_str();
        Ok(mark)
    }

    fn text(&mut self) -> SqlResult<&'t str> {
        let (length, rest) = self.0.split_once(':').ok_or_else(lost_parts)?;
        let length: usize = length.parse().map_err(|_| lost_parts())?;
        let (text, rest) = rest.split_at_checked(length).ok_or_else(lost_parts)?;
        self.0 = rest;
        Ok(text)
    }

    fn optional(&mut self) -> SqlResult<Option<&'t str>> {
        match self.mark()? {
            '+' => self.text().map(Some),
            _ => Ok(None),
        }
    }

    fn step(&mut self) -> SqlResult<Option<Step>> {
        let Some(name) = self.optional()? else {
            return Ok(None);
        };
        Ok(Some(Step {
            name: name.to_owned(),
            routine: self.mark()? == 'r',
            strict: self.mark()? == 's',
        }))
    }

    fn run(&mut self) -> SqlResult<Run> {
        Ok(Run {
            state: self.step()?.ok_or_else(lost_parts)?,
            inverse: self.step()?,
            initial: self.optional()?.map(str::to_owned),
            state_type: self.text()?.to_owned(),
            finish: self.step()?,
            finish_extra: self.mark()? == 'x',
        })
    }
}

pub(crate) fn unpacked(text: &str) -> SqlResult<Vec<Plan>> {
    let mut unpacking = Unpacking(text);
    let count: usize = unpacking.text()?.parse().map_err(|_| lost_parts())?;
    let mut plans = Vec::new();
    for _ in 0..count {
        let arguments = unpacking.text()?.split(',').filter_map(|oid| oid.parse().ok()).collect();
        let plain = unpacking.run()?;
        let moving = match unpacking.mark()? {
            'm' => Some(unpacking.run()?),
            _ => None,
        };
        plans.push(Plan {
            arguments,
            plain,
            moving,
        });
    }
    Ok(plans)
}

/// The plan whose argument types fit `actual` best; the only plan when there is one, whatever
/// the types, since its functions check them.
pub(crate) fn chosen_plan<'p>(
    plans: &'p [Plan],
    name: &str,
    actual: &[Option<SqlType>],
) -> SqlResult<&'p Plan> {
    let first = plans.first().ok_or_else(lost_parts)?;
    if plans.len() == 1 || actual.iter().all(Option::is_none) {
        return Ok(first);
    }
    let shown = || {
        let types: Vec<String> = actual
            .iter()
            .map(|own| own.map_or_else(|| "unknown".to_owned(), SqlType::name))
            .collect();
        format!("{name}({})", types.join(", "))
    };
    match best_overload(plans.iter().map(|plan| plan.arguments.as_slice()), actual) {
        Overload::Chosen(at, _) => plans.get(at).ok_or_else(lost_parts),
        Overload::Tied => Err(SqlError::new(
            SqlState::AMBIGUOUS_FUNCTION,
            format!("function {} is not unique", shown()),
        )
        .with_hint("Could not choose a best candidate function. You might need to add explicit type casts.")),
        Overload::Missing => Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("function {} does not exist", shown()),
        )
        .with_hint("No function matches the given name and argument types. You might need to add explicit type casts.")),
    }
}

/// The fold a call of the aggregate `name` with `arguments` becomes, `plans` being its
/// [`packed`] overloads.
pub(crate) fn rewritten_call(name: &str, plans: &str, arguments: Vec<Expr>, position: usize) -> Expr {
    let collected = if arguments.is_empty() {
        vec![Expr {
            kind: ExprKind::Literal(Literal::Boolean(true)),
            position,
        }]
    } else {
        arguments
    };
    let mut folded = vec![literal(name, position), literal(plans, position)];
    folded.extend(collected.into_iter().map(|argument| Expr {
        kind: ExprKind::Aggregate {
            function: AggregateFunction::ArrayAgg,
            argument: Some(Box::new(argument)),
            distinct: false,
        },
        position,
    }));
    Expr {
        kind: ExprKind::Function {
            name: FOLD_FUNCTION.to_owned(),
            arguments: folded,
        },
        position,
    }
}

/// `call` with `condition` as its `FILTER`, when it is a rewritten user aggregate call.
pub(crate) fn filtered(call: &mut Expr, condition: &Expr) -> bool {
    let ExprKind::Function { name, arguments } = &mut call.kind else {
        return false;
    };
    if name != FOLD_FUNCTION {
        return false;
    }
    for argument in arguments.iter_mut().skip(FOLD_HEADER) {
        let position = argument.position;
        let collected = std::mem::replace(argument, literal("", position));
        *argument = crate::aggregate::filtered(collected, condition.clone());
    }
    true
}

/// The error for `FILTER` or `OVER` on a function that is no aggregate.
pub(crate) fn not_an_aggregate(name: &str, windowed: bool) -> SqlError {
    SqlError::new(
        SqlState::WRONG_OBJECT_TYPE,
        if windowed {
            format!("OVER specified, but {name} is not a window function nor an aggregate function")
        } else {
            format!("FILTER specified, but {name} is not an aggregate function")
        },
    )
}

/// The type a rewritten call answers, when its only overload has no final function.
pub(crate) fn static_type(arguments: &[Expr]) -> Option<SqlType> {
    let ExprKind::Literal(Literal::String(plans)) = &arguments.get(1)?.kind else {
        return None;
    };
    let plans = unpacked(plans).ok()?;
    let [Plan { plain, .. }] = plans.as_slice() else {
        return None;
    };
    if plain.finish.is_some() {
        return None;
    }
    let tokens = crate::lexer::tokenize_in(&plain.state_type, crate::Dialect::PostgreSql).ok()?;
    let state_type = crate::parser::Parser::new(&plain.state_type, &tokens).sql_type().ok()?;
    (!state_type.is_dynamic()).then_some(state_type)
}

fn constant(value: Value) -> Expr {
    let sql_type = value.sql_type();
    Expr {
        kind: ExprKind::Constant { value, sql_type },
        position: 0,
    }
}

fn binary(operator: BinaryOperator, left: Expr, right: Expr) -> Expr {
    Expr {
        kind: ExprKind::Binary(operator, Box::new(left), Box::new(right)),
        position: 0,
    }
}

fn function(name: &str, arguments: Vec<Expr>) -> Expr {
    Expr {
        kind: ExprKind::Function {
            name: name.to_owned(),
            arguments,
        },
        position: 0,
    }
}

fn internal_call(name: &str, mut arguments: Vec<Expr>) -> Expr {
    let base = name.strip_prefix("pg_catalog.").unwrap_or(name);
    let operator = match base {
        "int2pl" | "int4pl" | "int8pl" | "int24pl" | "int42pl" | "int48pl" | "int84pl" | "float4pl" | "float8pl"
        | "numeric_add" | "interval_pl" | "cash_pl" => Some(BinaryOperator::Add),
        "int2mi" | "int4mi" | "int8mi" | "float4mi" | "float8mi" | "numeric_sub" | "interval_mi" => {
            Some(BinaryOperator::Subtract)
        }
        "int2mul" | "int4mul" | "int8mul" | "float4mul" | "float8mul" | "numeric_mul" => Some(BinaryOperator::Multiply),
        "int4div" | "int8div" | "float4div" | "float8div" | "numeric_div" => Some(BinaryOperator::Divide),
        "textcat" | "byteacat" => Some(BinaryOperator::Concat),
        _ => None,
    };
    if let (Some(operator), 2) = (operator, arguments.len()) {
        let right = arguments.pop().unwrap_or_else(|| constant(Value::Null));
        let left = arguments.pop().unwrap_or_else(|| constant(Value::Null));
        return binary(operator, left, right);
    }
    let renamed = if base.ends_with("larger") || base == "boolor_statefunc" {
        "greatest"
    } else if base.ends_with("smaller") || base == "booland_statefunc" {
        "least"
    } else {
        base
    };
    function(renamed, arguments)
}

fn call(evaluator: &Evaluator<'_>, name: &str, is_routine: bool, values: Vec<Value>) -> SqlResult<Value> {
    let arguments: Vec<Expr> = values.into_iter().map(constant).collect();
    let expr = if is_routine {
        crate::routines::marked_call(name.to_owned(), vec![None; arguments.len()], arguments, 0)
    } else {
        internal_call(name, arguments)
    };
    evaluator.eval(&expr, None)
}

fn initial_state(evaluator: &Evaluator<'_>, initial: Option<&str>, state_type: &str) -> SqlResult<Value> {
    let Some(initial) = initial else {
        return Ok(Value::Null);
    };
    let text = format!("CAST('{}' AS {state_type})", initial.replace('\'', "''"));
    let tokens = crate::lexer::tokenize_in(&text, crate::Dialect::PostgreSql)?;
    let mut parser = crate::parser::Parser::new(&text, &tokens);
    let expr = parser.expression()?;
    evaluator.eval(&expr, None)
}

fn rows_of(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(array) => array.items.clone(),
        _ => Vec::new(),
    }
}

fn text_at(values: &[Value], at: usize) -> String {
    values.get(at).and_then(Value::to_text).unwrap_or_default()
}

/// A user aggregate's state while rows are added to it and, in the moving mode, taken out.
pub(crate) struct RunningAggregate<'e> {
    evaluator: &'e Evaluator<'e>,
    run: &'e Run,
    arguments: usize,
    state: Value,
    waits_for_first: bool,
    counted: usize,
}

impl<'e> RunningAggregate<'e> {
    /// The aggregate before its first row; `moving` asks for the mode with an inverse
    /// function, which only a plan that [`Plan::moves`] has.
    pub(crate) fn new(evaluator: &'e Evaluator<'e>, plan: &'e Plan, moving: bool) -> SqlResult<Self> {
        let run = plan.moving.as_ref().filter(|_| moving).unwrap_or(&plan.plain);
        let mut running = Self {
            evaluator,
            run,
            arguments: plan.arguments.len(),
            state: Value::Null,
            waits_for_first: false,
            counted: 0,
        };
        running.reset()?;
        Ok(running)
    }

    pub(crate) fn reset(&mut self) -> SqlResult<()> {
        self.state = initial_state(self.evaluator, self.run.initial.as_deref(), &self.run.state_type)?;
        self.waits_for_first = self.state.is_null() && self.run.state.strict;
        self.counted = 0;
        Ok(())
    }

    pub(crate) fn add(&mut self, inputs: Vec<Value>) -> SqlResult<()> {
        if self.run.state.strict {
            if inputs.iter().any(Value::is_null) {
                return Ok(());
            }
            if self.waits_for_first
                && let Some(first) = inputs.first()
            {
                self.state = first.clone();
                self.waits_for_first = false;
                self.counted += 1;
                return Ok(());
            }
            if self.state.is_null() {
                return Ok(());
            }
        }
        self.counted += 1;
        self.state = self.stepped(&self.run.state, inputs)?;
        Ok(())
    }

    /// Takes a row that was added before out again; `false` when the state has to be made
    /// anew from the rows that remain.
    pub(crate) fn remove(&mut self, inputs: Vec<Value>) -> SqlResult<bool> {
        let Some(inverse) = &self.run.inverse else {
            return Ok(false);
        };
        if self.run.state.strict && inputs.iter().any(Value::is_null) {
            return Ok(true);
        }
        if self.counted <= 1 {
            self.reset()?;
            return Ok(true);
        }
        if self.state.is_null() && inverse.strict {
            return Ok(false);
        }
        self.state = self.stepped(inverse, inputs)?;
        self.counted -= 1;
        Ok(!self.state.is_null())
    }

    fn stepped(&self, step: &Step, inputs: Vec<Value>) -> SqlResult<Value> {
        let mut arguments = Vec::with_capacity(inputs.len() + 1);
        arguments.push(self.state.clone());
        arguments.extend(inputs);
        call(self.evaluator, &step.name, step.routine, arguments)
    }

    /// The aggregate over the rows it holds.
    pub(crate) fn current(&self) -> SqlResult<Value> {
        let Some(finish) = &self.run.finish else {
            return Ok(self.state.clone());
        };
        if finish.strict && finish.routine && self.state.is_null() {
            return Ok(Value::Null);
        }
        let mut arguments = vec![self.state.clone()];
        if self.run.finish_extra {
            arguments.extend((0..self.arguments).map(|_| Value::Null));
        }
        call(self.evaluator, &finish.name, finish.routine, arguments)
    }
}

impl Plan {
    /// Whether rows can be taken out of its state again.
    pub(crate) fn moves(&self) -> bool {
        self.moving.is_some()
    }

    /// Whether it is an aggregate of no arguments, such as `CREATE AGGREGATE n(*)` makes.
    pub(crate) fn takes_no_arguments(&self) -> bool {
        self.arguments.is_empty()
    }
}

/// The fold a user aggregate call became: the state function over every collected row, then
/// the final function.
pub(crate) fn fold(evaluator: &Evaluator<'_>, values: &[Value]) -> SqlResult<Value> {
    if values.len() <= FOLD_HEADER {
        return Err(lost_parts());
    }
    let name = text_at(values, 0);
    let plans = unpacked(&text_at(values, 1))?;
    let mut columns: Vec<std::vec::IntoIter<Value>> = Vec::with_capacity(values.len() - FOLD_HEADER);
    let mut types = Vec::with_capacity(values.len() - FOLD_HEADER);
    let mut row_count = 0;
    for value in &values[FOLD_HEADER..] {
        let rows = rows_of(value);
        types.push(rows.iter().find_map(Value::sql_type));
        row_count = row_count.max(rows.len());
        columns.push(rows.into_iter());
    }
    let plan = chosen_plan(&plans, &name, &types)?;
    let mut running = RunningAggregate::new(evaluator, plan, false)?;
    for _ in 0..row_count {
        let inputs: Vec<Value> = columns.iter_mut().map(|column| column.next().unwrap_or(Value::Null)).collect();
        running.add(if plan.takes_no_arguments() { Vec::new() } else { inputs })?;
    }
    running.current()
}

#[cfg(test)]
mod tests {
    use super::{AggregateDefinition, decode, encode, packed, plan, unpacked};

    #[test]
    fn definitions_round_trip() {
        let definition = AggregateDefinition {
            name: "avg2".to_owned(),
            argument_types: vec!["float8".to_owned()],
            direct_arguments: 0,
            options: vec![
                ("sfunc".to_owned(), "float8_accum".to_owned()),
                ("stype".to_owned(), "float8[]".to_owned()),
                ("initcond".to_owned(), "{0,0,0}".to_owned()),
            ],
        };
        assert_eq!(decode(&encode(&definition)).unwrap(), definition);
        assert!(decode(&[9]).is_err());
    }

    #[test]
    fn plans_round_trip_with_any_text_and_damaged_ones_are_refused() {
        let definition = AggregateDefinition {
            name: "joined".to_owned(),
            argument_types: vec!["value text".to_owned(), "int".to_owned()],
            direct_arguments: 0,
            options: [
                ("sfunc", "append"),
                ("stype", "text"),
                ("initcond", "3:é+-"),
                ("msfunc", "append"),
                ("minvfunc", "cut"),
                ("mstype", "text"),
            ]
            .map(|(option, value)| (option.to_owned(), value.to_owned()))
            .to_vec(),
        };
        let plans = vec![plan(&definition, &mut |name| Ok((name == "append").then_some(true))).unwrap()];
        let text = packed(&plans);
        assert_eq!(unpacked(&text).unwrap(), plans);
        for end in (0..text.len()).filter(|end| text.is_char_boundary(*end)) {
            assert!(unpacked(&text[..end]).is_err());
        }
    }
}
