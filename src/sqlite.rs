//! Invocation-only sqlite3 subset over the same connection and WAL adapter as turso.exec.
use dekopon_turso_sql_io::turso_core::{
    Connection, IO, LimboError, Numeric, Statement, StepResult, Value,
};
use rustpython_vm::{
    AsObject, PyPayload, PyResult, VirtualMachine, builtins::PyUtf8StrRef, function::FuncArgs,
    pyclass,
};
use std::{
    cell::{Cell, RefCell},
    num::NonZeroUsize,
    rc::Rc,
    sync::Arc,
};

use sqlite_module::engine_error;

type EngineHandle = (Arc<Connection>, Arc<dyn IO>);
thread_local! {
    static CURRENT: RefCell<Option<EngineHandle>> = RefCell::new(None);
}

pub(crate) fn with_connection<T>(
    connection: &Arc<Connection>,
    engine: &Arc<dyn IO>,
    run: impl FnOnce() -> T,
) -> Result<T, LimboError> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CURRENT.with(|cell| *cell.borrow_mut() = None);
        }
    }
    CURRENT.with(|cell| *cell.borrow_mut() = Some((Arc::clone(connection), Arc::clone(engine))));
    let _reset = Reset;
    let result = run();
    // The VM can exit with a live write transaction on either success or exception.
    // Discard it before the shared adapter checkpoints committed WAL frames.
    if !connection.get_auto_commit() {
        execute_no_rows(connection, engine, "ROLLBACK", Vec::new())?;
    }
    Ok(result)
}

pub(crate) fn active() -> bool {
    CURRENT.with(|cell| cell.borrow().is_some())
}

#[rustpython_vm::pymodule(name = "sqlite3")]
pub(crate) mod sqlite_module {
    use super::*;
    use rustpython_vm::{
        Py, TryFromObject,
        builtins::{PyList, PyModule, PyTuple, PyTupleRef, PyTypeRef},
    };

    use crate::exception::{ExceptionClass, immutable_exception_type};

    fn module_exec(vm: &VirtualMachine, module: &Py<PyModule>) -> PyResult<()> {
        __module_exec(vm, module);
        module.set_attr("Error", error(vm)?, vm)?;
        module.set_attr("IntegrityError", integrity_error(vm)?, vm)?;
        module.set_attr("OperationalError", operational_error(vm)?, vm)?;
        module.set_attr("ProgrammingError", programming_error(vm)?, vm)?;
        Ok(())
    }

    fn error(vm: &VirtualMachine) -> PyResult<PyTypeRef> {
        thread_local! { static CLASS: ExceptionClass = const { ExceptionClass::new() }; }
        immutable_exception_type(
            &CLASS,
            vm,
            "sqlite3",
            "Error",
            vm.ctx.exceptions.value_error.to_owned(),
        )
    }

    fn integrity_error(vm: &VirtualMachine) -> PyResult<PyTypeRef> {
        thread_local! { static CLASS: ExceptionClass = const { ExceptionClass::new() }; }
        immutable_exception_type(&CLASS, vm, "sqlite3", "IntegrityError", error(vm)?)
    }

    fn operational_error(vm: &VirtualMachine) -> PyResult<PyTypeRef> {
        thread_local! { static CLASS: ExceptionClass = const { ExceptionClass::new() }; }
        immutable_exception_type(&CLASS, vm, "sqlite3", "OperationalError", error(vm)?)
    }

    fn programming_error(vm: &VirtualMachine) -> PyResult<PyTypeRef> {
        thread_local! { static CLASS: ExceptionClass = const { ExceptionClass::new() }; }
        immutable_exception_type(&CLASS, vm, "sqlite3", "ProgrammingError", error(vm)?)
    }

    pub(super) fn engine_error(
        vm: &VirtualMachine,
        cause: LimboError,
        context: &str,
    ) -> rustpython_vm::builtins::PyBaseExceptionRef {
        let class = match cause {
            LimboError::Constraint(_) | LimboError::ForeignKeyConstraint(_) => integrity_error(vm),
            _ => operational_error(vm),
        };
        crate::exception::exception(vm, class, format!("{cause}{context}"))
    }

    fn closed_error(vm: &VirtualMachine) -> rustpython_vm::builtins::PyBaseExceptionRef {
        crate::exception::exception(vm, programming_error(vm), "connection closed")
    }

    #[pyattr]
    #[pyclass(module = "sqlite3", name = "Connection")]
    #[derive(Debug, PyPayload)]
    pub(crate) struct SqlConnection {
        closed: Rc<Cell<bool>>,
    }

    #[pyclass]
    impl SqlConnection {
        #[pymethod]
        fn close(&self, vm: &VirtualMachine) -> PyResult<()> {
            if self.closed.get() {
                return Ok(());
            }
            self.rollback(vm)?;
            self.closed.set(true);
            Ok(())
        }

        #[pymethod]
        fn commit(&self, vm: &VirtualMachine) -> PyResult<()> {
            self.finish_transaction("COMMIT", vm)
        }

        #[pymethod]
        fn rollback(&self, vm: &VirtualMachine) -> PyResult<()> {
            self.finish_transaction("ROLLBACK", vm)
        }

        #[pymethod]
        fn execute(
            &self,
            sql: PyUtf8StrRef,
            parameters: FuncArgs,
            vm: &VirtualMachine,
        ) -> PyResult<Cursor> {
            self.ensure_open(vm)?;
            check_sql(&sql, vm)?;
            if parameters.args.len() > 1
                || parameters.kwargs.keys().any(|k| k != "parameters")
                || (!parameters.args.is_empty() && !parameters.kwargs.is_empty())
            {
                return Err(
                    vm.new_type_error("execute accepts SQL and one optional tuple of parameters")
                );
            }
            let params = parameters
                .args
                .first()
                .or_else(|| parameters.kwargs.get("parameters"))
                .map(|p| PyTupleRef::try_from_object(vm, p.clone()))
                .transpose()?;
            // Validate parameters before preparing against broker-owned durable files.
            let values = params
                .as_ref()
                .map(|params| tuple_values(params, vm))
                .transpose()?;
            let (connection, engine) = self.connection(vm)?;
            check_statement(
                &connection,
                &sql,
                Some(values.as_ref().map_or(0, Vec::len)),
                vm,
            )?;
            if connection.get_auto_commit() && is_write(&sql) {
                run_sql(&connection, &engine, "BEGIN", vm)?;
            }
            let mut stmt = connection
                .prepare(sql.as_str())
                .map_err(|cause| engine_error(vm, cause, ""))?;
            bind_all(&mut stmt, values.unwrap_or_default())
                .map_err(|cause| engine_error(vm, cause, ""))?;
            let mut rows = Vec::new();
            let mut bytes = 0;
            while next_row(&mut stmt, &engine).map_err(|cause| engine_error(vm, cause, ""))? {
                check_limit("SQL result", rows.len() + 1, MAX_ROWS, "rows", vm)?;
                let row = stmt
                    .row()
                    .ok_or_else(|| vm.new_value_error("missing SQL row"))?;
                let values = row.get_values().cloned().collect::<Vec<_>>();
                check_limit("SQL result", values.len(), 32, "columns", vm)?;
                bytes += values.iter().map(value_size).sum::<usize>();
                check_limit("SQL result", bytes, 131_072, "bytes", vm)?;
                rows.push(values);
            }
            Ok(Cursor {
                rows: RefCell::new(rows),
                index: RefCell::new(0),
                closed: Rc::clone(&self.closed),
            })
        }

        #[pymethod]
        fn executemany(
            &self,
            sql: PyUtf8StrRef,
            seq_of_parameters: rustpython_vm::PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult<Cursor> {
            self.ensure_open(vm)?;
            check_sql(&sql, vm)?;
            if !is_write(&sql) {
                return Err(vm.new_value_error(
                    "executemany accepts INSERT, UPDATE, DELETE or REPLACE statements",
                ));
            }
            let tuples: Vec<rustpython_vm::PyObjectRef> =
                if let Some(list) = seq_of_parameters.downcast_ref::<PyList>() {
                    let items = list.borrow_vec();
                    check_limit("executemany", items.len(), MAX_ROWS, "parameter tuples", vm)?;
                    items.to_vec()
                } else if let Some(tuple) = seq_of_parameters.downcast_ref::<PyTuple>() {
                    check_limit("executemany", tuple.len(), MAX_ROWS, "parameter tuples", vm)?;
                    tuple.to_vec()
                } else {
                    return Err(vm.new_type_error(
                        "executemany accepts a list or tuple of parameter tuples",
                    ));
                };
            // Validate every tuple before the first write: nothing below can refuse a row
            // for type, count or size, so only a step failure remains after BEGIN.
            let batch = tuples
                .into_iter()
                .map(|item| {
                    let tuple = PyTupleRef::try_from_object(vm, item)?;
                    tuple_values(&tuple, vm)
                })
                .collect::<PyResult<Vec<_>>>()?;
            let (connection, engine) = self.connection(vm)?;
            let columns = check_statement(&connection, &sql, batch.first().map(Vec::len), vm)?;
            if columns > 0 {
                return Err(vm.new_value_error("executemany statement must not return rows"));
            }
            if batch.iter().any(|values| values.len() != batch[0].len()) {
                return Err(vm.new_value_error("parameter count mismatch"));
            }
            if !batch.is_empty() {
                let had_pending = !connection.get_auto_commit();
                if !had_pending {
                    run_sql(&connection, &engine, "BEGIN", vm)?;
                }
                run_sql(&connection, &engine, "SAVEPOINT executemany", vm)?;
                let written = batch.into_iter().try_for_each(|values| {
                    execute_no_rows(&connection, &engine, sql.as_str(), values)
                });
                match written {
                    Ok(()) => run_sql(&connection, &engine, "RELEASE executemany", vm)?,
                    Err(error) => {
                        if connection.get_auto_commit() {
                            // The engine already rolled back the whole transaction (an
                            // `OR ROLLBACK` conflict clause) and dropped the savepoint.
                            return Err(engine_error(
                                vm,
                                error,
                                if had_pending {
                                    "; executemany failed and the engine rolled back the whole \
                                     transaction: earlier pending writes were lost"
                                } else {
                                    "; executemany failed and the engine rolled back the transaction"
                                },
                            ));
                        }
                        run_sql(&connection, &engine, "ROLLBACK TO executemany", vm)?;
                        run_sql(&connection, &engine, "RELEASE executemany", vm)?;
                        return Err(engine_error(vm, error, ""));
                    }
                }
            }
            Ok(Cursor {
                rows: RefCell::new(Vec::new()),
                index: RefCell::new(0),
                closed: Rc::clone(&self.closed),
            })
        }
    }

    impl SqlConnection {
        fn ensure_open(&self, vm: &VirtualMachine) -> PyResult<()> {
            if self.closed.get() {
                Err(closed_error(vm))
            } else {
                self.connection(vm).map(|_| ())
            }
        }
        fn finish_transaction(&self, statement: &str, vm: &VirtualMachine) -> PyResult<()> {
            self.ensure_open(vm)?;
            let (connection, engine) = self.connection(vm)?;
            if !connection.get_auto_commit() {
                run_sql(&connection, &engine, statement, vm)?;
            }
            Ok(())
        }
        fn connection(&self, vm: &VirtualMachine) -> PyResult<EngineHandle> {
            CURRENT
                .with(|cell| cell.borrow().clone())
                .ok_or_else(|| vm.new_value_error("connection outside invocation"))
        }
    }

    #[pyattr]
    #[pyclass(module = "sqlite3", name = "Cursor")]
    #[derive(Debug, PyPayload)]
    pub(crate) struct Cursor {
        rows: RefCell<Vec<Vec<Value>>>,
        index: RefCell<usize>,
        closed: Rc<Cell<bool>>,
    }
    #[pyclass]
    impl Cursor {
        #[pymethod]
        fn fetchone(&self, vm: &VirtualMachine) -> PyResult<rustpython_vm::PyObjectRef> {
            if self.closed.get() {
                return Err(closed_error(vm));
            }
            let mut index = self.index.borrow_mut();
            let rows = self.rows.borrow();
            let value = rows.get(*index);
            if value.is_some() {
                *index += 1;
            }
            Ok(value
                .map(|v| {
                    vm.ctx
                        .new_tuple(v.iter().map(|cell| convert(cell, vm)).collect())
                        .into()
                })
                .unwrap_or_else(|| vm.ctx.none()))
        }
        #[pymethod]
        fn fetchall(&self, vm: &VirtualMachine) -> PyResult<rustpython_vm::PyObjectRef> {
            if self.closed.get() {
                return Err(closed_error(vm));
            }
            let mut index = self.index.borrow_mut();
            let rows = self.rows.borrow();
            let remainder = rows[*index..]
                .iter()
                .map(|row| {
                    vm.ctx
                        .new_tuple(row.iter().map(|cell| convert(cell, vm)).collect())
                        .into()
                })
                .collect();
            *index = rows.len();
            Ok(vm.ctx.new_list(remainder).into())
        }
    }

    #[pyfunction]
    fn connect(args: FuncArgs, vm: &VirtualMachine) -> PyResult<SqlConnection> {
        if !args.args.is_empty() || !args.kwargs.is_empty() {
            return Err(vm.new_type_error("sqlite3.connect() is pathless"));
        }
        if CURRENT.with(|cell| cell.borrow().is_none()) {
            return Err(vm.new_value_error("sqlite unavailable outside invocation"));
        }
        Ok(SqlConnection {
            closed: Rc::new(Cell::new(false)),
        })
    }
}

const MAX_ROWS: usize = 256;
const WRITE_VERBS: [&str; 4] = ["insert", "update", "delete", "replace"];

fn first_keyword(sql: &str) -> String {
    let mut rest = sql;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("--") {
            rest = after.split_once('\n').map_or("", |(_, tail)| tail);
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.split_once("*/").map_or("", |(_, tail)| tail);
        } else {
            break;
        }
    }
    rest.chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase()
}

fn check_limit(
    what: &str,
    size: usize,
    limit: usize,
    units: &str,
    vm: &VirtualMachine,
) -> PyResult<()> {
    if size > limit {
        return Err(vm.new_value_error(format!("{what} exceeds {limit} {units} (got {size})")));
    }
    Ok(())
}

fn check_sql(sql: &PyUtf8StrRef, vm: &VirtualMachine) -> PyResult<()> {
    if sql.as_str().is_empty() {
        return Err(vm.new_value_error("SQL is empty"));
    }
    check_limit("SQL statement", sql.as_str().len(), 4096, "bytes", vm)
}

fn is_write(sql: &PyUtf8StrRef) -> bool {
    WRITE_VERBS.contains(&first_keyword(sql.as_str()).as_str())
}

fn tuple_values(
    params: &rustpython_vm::builtins::PyTupleRef,
    vm: &VirtualMachine,
) -> PyResult<Vec<Value>> {
    check_limit("SQL statement", params.len(), 64, "parameters", vm)?;
    params.iter().map(|param| parameter(param, vm)).collect()
}

fn check_statement(
    connection: &Arc<Connection>,
    sql: &PyUtf8StrRef,
    parameter_count: Option<usize>,
    vm: &VirtualMachine,
) -> PyResult<usize> {
    let stmt = connection
        .prepare(sql.as_str())
        .map_err(|cause| engine_error(vm, cause, ""))?;
    if !sql.as_str()[stmt.tail_offset()..]
        .trim_matches(|c: char| c.is_whitespace() || c == ';')
        .is_empty()
    {
        return Err(vm.new_value_error("one statement only"));
    }
    if parameter_count.is_some_and(|count| stmt.parameters_count() != count) {
        return Err(vm.new_value_error("parameter count mismatch"));
    }
    Ok(stmt.num_columns())
}

fn bind_all(stmt: &mut Statement, values: Vec<Value>) -> Result<(), LimboError> {
    for (index, value) in values.into_iter().enumerate() {
        stmt.bind_at(NonZeroUsize::MIN.saturating_add(index), value)?;
    }
    Ok(())
}

fn next_row(stmt: &mut Statement, engine: &Arc<dyn IO>) -> Result<bool, LimboError> {
    loop {
        match stmt.step()? {
            StepResult::Row => return Ok(true),
            StepResult::Done => return Ok(false),
            StepResult::IO => engine.step()?,
            StepResult::Busy | StepResult::Sleep { .. } | StepResult::Yield => {
                return Err(LimboError::Busy);
            }
            StepResult::Interrupt => return Err(LimboError::Interrupt),
        }
    }
}

fn value_size(value: &Value) -> usize {
    match value {
        Value::Text(s) => s.as_str().len(),
        Value::Blob(b) => b.len(),
        _ => 8,
    }
}

fn convert(value: &Value, vm: &VirtualMachine) -> rustpython_vm::PyObjectRef {
    match value {
        Value::Null => vm.ctx.none(),
        Value::Numeric(Numeric::Integer(n)) => vm.ctx.new_int(*n).into(),
        Value::Numeric(Numeric::Float(n)) => vm.ctx.new_float(f64::from(*n)).into(),
        Value::Text(s) => vm.ctx.new_str(s.as_str()).into(),
        Value::Blob(b) => vm.ctx.new_bytes(b.as_slice().to_vec()).into(),
    }
}

fn run_sql(
    connection: &Arc<Connection>,
    engine: &Arc<dyn IO>,
    sql: &str,
    vm: &VirtualMachine,
) -> PyResult<()> {
    execute_no_rows(connection, engine, sql, Vec::new())
        .map_err(|cause| engine_error(vm, cause, ""))
}

fn execute_no_rows(
    connection: &Arc<Connection>,
    engine: &Arc<dyn IO>,
    sql: &str,
    values: Vec<Value>,
) -> Result<(), LimboError> {
    let mut stmt = connection.prepare(sql)?;
    bind_all(&mut stmt, values)?;
    if next_row(&mut stmt, engine)? {
        return Err(LimboError::InternalError(
            "unexpected row from SQL write".into(),
        ));
    }
    Ok(())
}

fn parameter(param: &rustpython_vm::PyObjectRef, vm: &VirtualMachine) -> PyResult<Value> {
    use rustpython_vm::{
        TryFromObject,
        builtins::{PyBytes, PyFloat, PyUtf8StrRef},
    };
    if vm.is_none(param) {
        return Ok(Value::Null);
    }
    if param.class().is(vm.ctx.types.bool_type) {
        return Ok(Value::from_i64(i64::from(param.clone().try_to_bool(vm)?)));
    }
    if param.class().is(vm.ctx.types.int_type) {
        return i64::try_from_object(vm, param.clone()).map(Value::from_i64);
    }
    if param.class().is(vm.ctx.types.float_type)
        && let Some(float) = param.downcast_ref::<PyFloat>()
    {
        let number = float.to_f64();
        if !number.is_finite() {
            return Err(vm.new_value_error("nonfinite SQL parameter"));
        }
        return Ok(Value::from_f64(number));
    }
    if param.class().is(vm.ctx.types.str_type) {
        let string = PyUtf8StrRef::try_from_object(vm, param.clone())?;
        check_limit(
            "SQL text parameter",
            string.as_str().len(),
            4096,
            "bytes",
            vm,
        )?;
        return Ok(Value::build_text(string.as_str().to_owned()));
    }
    if param.class().is(vm.ctx.types.bytes_type)
        && let Some(bytes) = param.downcast_ref::<PyBytes>()
    {
        let bytes = bytes.as_bytes();
        check_limit("SQL blob parameter", bytes.len(), 4096, "bytes", vm)?;
        return Ok(Value::from_blob(bytes.to_vec()));
    }
    Err(vm.new_type_error("unsupported SQL parameter"))
}
