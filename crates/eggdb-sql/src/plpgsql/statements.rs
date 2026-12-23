use crate::ast::Statement;
use crate::dialect::Dialect;
use crate::error::{SqlError, SqlResult};
use crate::execute::{self, TableCache};
use crate::name_resolution::Binding;
use crate::routines::{self, Prefetch};
use crate::session::{PLSQL_BLOCK_TAG, QueryResult};
use crate::settings::Settings;
use crate::store::KeyValueWrite;

pub(crate) fn processed_rows(result: &QueryResult) -> u64 {
    if result.columns.is_some() {
        return result.rows.len() as u64;
    }
    result
        .tag
        .rsplit(' ')
        .next()
        .and_then(|count| count.parse().ok())
        .unwrap_or(0)
}

pub(crate) fn may_change_catalog(statement: &Statement) -> bool {
    !matches!(
        statement,
        Statement::Select(_)
            | Statement::Query(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Merge(_)
            | Statement::Call(_)
            | Statement::Do(_)
            | Statement::With(_)
    )
}

fn not_in_routine(what: &str) -> SqlError {
    SqlError::not_supported(format!("{what} inside a PL/pgSQL or SQL function"))
}

pub(crate) fn run_sql(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    settings: &Settings,
    statement: Statement,
    dialect: Dialect,
) -> SqlResult<QueryResult> {
    let scope = crate::triggers::enter_nested_statement();
    let result = run_statement(writer, tables, settings, statement, dialect)?;
    crate::user_types::check_left_domain_values(&*writer)?;
    crate::triggers::finish_nested_statement(writer, tables, settings, scope)?;
    Ok(result)
}

fn run_statement(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    settings: &Settings,
    mut statement: Statement,
    dialect: Dialect,
) -> SqlResult<QueryResult> {
    crate::cancel::check()?;
    if dialect == Dialect::MySql {
        crate::undo_marks::mark_procedure_statement();
    }
    crate::triggers::replace_transition_tables(&mut statement)?;
    crate::roles::check_statement(settings, &statement)?;
    let binding = Binding {
        settings,
        walk_expressions: true,
        target_privilege: Some(crate::roles::target_privilege(&statement)),
    };
    match statement {
        Statement::Select(mut select) => {
            binding.select(&*writer, tables, &mut select)?;
            crate::current_row::identify(&*writer, tables, &mut select, &[])?;
            crate::row_locks::lock_selected_rows(&*writer, tables, &mut select)?;
            routines::prepare_select(writer, tables, settings, &mut select, Prefetch::NonVolatile)?;
            execute::select(&*writer, tables, &select, false)
        }
        Statement::Query(mut query) => {
            binding.query(&*writer, tables, &mut query)?;
            crate::current_row::identify_query(&*writer, tables, &mut query)?;
            crate::row_locks::lock_query_rows(&*writer, tables, &mut query)?;
            routines::prepare_query(writer, tables, settings, &mut query, Prefetch::NonVolatile)?;
            execute::query(&*writer, tables, &query, false)
        }
        Statement::Insert(mut insert) => {
            binding.insert(&*writer, tables, &mut insert)?;
            routines::prepare_insert(writer, tables, settings, &mut insert)?;
            execute::insert(writer, tables, &insert)
        }
        Statement::Update(mut update) => {
            binding.update(&*writer, tables, &mut update)?;
            routines::prepare_update(writer, tables, settings, &mut update)?;
            execute::update(writer, tables, &update)
        }
        Statement::Delete(mut delete) => {
            binding.delete(&*writer, tables, &mut delete)?;
            routines::prepare_delete(writer, tables, settings, &mut delete)?;
            execute::delete(writer, tables, &delete)
        }
        Statement::Call(mut call) => {
            for argument in &mut call.arguments {
                binding.condition(&*writer, tables, argument)?;
            }
            routines::call_procedure(writer, tables, settings, &call)
        }
        Statement::Do(block) if block.dialect.is_some() => Err(SqlError::not_supported(
            "DO LANGUAGE with another dialect inside a function",
        )),
        Statement::Do(block) => routines::run_do(writer, tables, settings, &block.code),
        Statement::Merge(mut merge) => {
            binding.merge(&*writer, tables, &mut merge)?;
            if dialect == crate::Dialect::PostgreSql {
                routines::prepare_merge(writer, tables, settings, &mut merge)?;
            }
            crate::merge::merge(writer, tables, &merge)
        }
        Statement::CreateTableAs(mut create) => {
            crate::create_table_as::run(writer, tables, &binding, dialect, &mut create)
        }
        Statement::MultitableInsert(mut insert) => {
            crate::multitable_insert::run(writer, tables, &binding, &mut insert)
        }
        Statement::With(with) => crate::with_statement::run(writer, tables, &with, &binding),
        Statement::Truncate(mut truncate) => {
            for table in &mut truncate.tables {
                binding.target(&*writer, tables, table)?;
            }
            crate::truncate::truncate(writer, tables, &truncate, dialect)
        }
        Statement::CreateTable(mut create) => {
            binding.create_table(&*writer, tables, &mut create)?;
            execute::create_table(writer, tables, &create, dialect)
        }
        Statement::DropTable {
            mut names,
            if_exists,
            cascade,
        } => {
            binding.names(&*writer, tables, &mut names)?;
            execute::drop_tables(writer, tables, &names, if_exists, cascade, dialect)
        }
        Statement::CreateIndex(mut create) => {
            binding.names(&*writer, tables, std::slice::from_mut(&mut create.table))?;
            crate::indexes::create_index(writer, tables, &create, dialect)
        }
        Statement::DropIndex(mut drop) => {
            if let Some(table) = &mut drop.table {
                binding.names(&*writer, tables, std::slice::from_mut(table))?;
            }
            crate::indexes::drop_index(writer, tables, &drop, dialect)
        }
        Statement::AlterTable(mut alter) => {
            binding.alter_table(&*writer, tables, &mut alter)?;
            crate::alter::alter_table(writer, tables, &alter, dialect)
        }
        Statement::CreateSchema {
            name,
            if_not_exists,
            elements,
        } => crate::schemas::create_schema_with(
            writer,
            tables,
            settings,
            &name,
            if_not_exists,
            elements,
            dialect,
        ),
        Statement::CreateView(create) => {
            let _describing = crate::materialized_views::describing();
            let context = crate::views::ViewContext {
                settings: Some(settings),
                dialect,
            };
            crate::sqlite_schema_text::create_view(writer, tables, &create, &context)
        }
        Statement::DropView {
            mut names,
            if_exists,
            cascade,
        } => {
            binding.names(&*writer, tables, &mut names)?;
            crate::views::drop_views(writer, tables, &names, if_exists, cascade, dialect)
        }
        Statement::AlterView(mut alter) => {
            binding.names(&*writer, tables, std::slice::from_mut(&mut alter.name))?;
            crate::views::alter_view(writer, tables, &alter, dialect, Some(settings))
        }
        Statement::Role(crate::roles::RoleStatement::SetRole { .. }) => {
            Err(not_in_routine("SET ROLE"))
        }
        Statement::Role(mut role) => {
            binding.names(&*writer, tables, role.tables_mut())?;
            crate::roles::run(writer, settings, &role)
        }
        Statement::SetConstraints { names, deferred } => {
            crate::set_constraints::run_in_routine(
                writer,
                tables,
                settings,
                names.as_deref(),
                deferred,
            )
        }
        Statement::CreateSequence(mut create) => {
            create.name.text = crate::schemas::creation_name(&*writer, &create.name)?;
            crate::sequences::create_sequence(writer, tables, &create, dialect)
        }
        Statement::DropSequence {
            mut names,
            if_exists,
            cascade,
        } => {
            binding.names(&*writer, tables, &mut names)?;
            crate::sequences::drop_sequences(writer, tables, &names, if_exists, cascade, dialect)
        }
        Statement::CreateTrigger(mut create) => {
            binding.names(&*writer, tables, std::slice::from_mut(&mut create.table))?;
            if let Some(referenced) = &mut create.referenced {
                binding.names(&*writer, tables, std::slice::from_mut(referenced))?;
            }
            crate::triggers::create_trigger(writer, tables, &create)
        }
        Statement::RowSecurity(mut statement) => {
            let mut names = [statement.table_mut().clone()];
            binding.names(&*writer, tables, &mut names)?;
            let [resolved] = names;
            *statement.table_mut() = resolved;
            crate::row_security::run(writer, settings, &statement)
        }
        Statement::DropTrigger(mut drop) => {
            if let Some(table) = &mut drop.table {
                binding.names(&*writer, tables, std::slice::from_mut(table))?;
            }
            crate::triggers::drop_triggers(writer, tables, &drop, dialect)
        }
        Statement::EnableTrigger(mut enable) => {
            binding.names(&*writer, tables, std::slice::from_mut(&mut enable.table))?;
            crate::triggers::enable_triggers(writer, tables, &enable, dialect)
        }
        Statement::AlterTrigger(alter) => crate::triggers::alter_trigger(writer, tables, &alter),
        Statement::CreateRoutine(create) => {
            let check = routines::BodyCheck::of_setting(
                settings.get("check_function_bodies").ok().as_deref(),
            );
            routines::create_routine(writer, tables, &create, check)
        }
        Statement::DropRoutine(drop) => routines::drop_routines(writer, tables, &drop, dialect),
        Statement::AlterRoutine(alter) if dialect == Dialect::Oracle => {
            routines::alter_routine(writer, tables, &alter, dialect)
        }
        Statement::PlsqlBlock(block) => {
            crate::plpgsql::run_anonymous_block(writer, tables, settings, &block)?;
            Ok(QueryResult::command(PLSQL_BLOCK_TAG))
        }
        Statement::CreatePackage(create) => crate::plsql::create_package(writer, tables, &create),
        Statement::DropPackage(drop) => crate::plsql::drop_package(writer, &drop),
        Statement::AlterPackage(alter) => crate::plsql::alter_package(&*writer, &alter),
        Statement::Ignored { tag, notice } => {
            let result = QueryResult::command(tag);
            Ok(match notice {
                Some(notice) => result.with_notice(notice),
                None => result,
            })
        }
        Statement::Begin { .. }
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint(_) => Err(not_in_routine("a transaction command")),
        Statement::Set { .. } | Statement::Reset { .. } => Err(not_in_routine("SET")),
        _ => Err(not_in_routine("this statement")),
    }
}
