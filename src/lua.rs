//! Lua source writer — port of `lua/lua.cpp`.
//!
//! Walks the finished [`Ast`] and emits readable Lua source into an internal
//! buffer, which is then written to the output file. The C++ original writes
//! raw bytes through the Win32 API; this port keeps a `Vec<u8>` buffer so the
//! byte-level string escaping (including the UTF-8 validation pass in
//! `write_string`) behaves identically on every platform.
//!
//! Statements/expressions are referenced by arena indices (`usize`); the
//! writer never mutates the AST, so borrows are short-lived. Scope names are
//! resolved through `SlotScopeRef::owner`.

use std::rc::Rc;

use crate::ast::types::{
    BinaryOp, ConstantKind, ExpressionData, ExpressionType, FunctionCall,
    StatementType, TableField, UnaryOp, Variable, VariableType,
};
use crate::ast::Ast;
use crate::bytecode::Bytecode;
use crate::error::Error;
use crate::progress::Progress;

const NEW_LINE: &str = "\r\n";
const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

const DOUBLE_SIGN: u64 = 0x8000_0000_0000_0000;
const DOUBLE_EXPONENT: u64 = 0x7FF0_0000_0000_0000;

/// The Lua writer, port of `Lua`.
pub struct Lua<'a, 'p> {
    bytecode: Rc<Bytecode>,
    ast: &'a Ast,
    progress: &'p mut (dyn Progress + 'p),
    /// Output file path (port of `Lua::filePath`). Used for error messages
    /// and reported back to the caller after [`Self::run`].
    pub file_path: String,
    minimize_diffs: bool,
    unrestricted_ascii: bool,
    write_buffer: Vec<u8>,
    indent_level: usize,
    prototype_data_left: u64,
}

impl<'a, 'p> Lua<'a, 'p> {
    pub fn new(
        bytecode: Rc<Bytecode>,
        ast: &'a Ast,
        file_path: String,
        minimize_diffs: bool,
        unrestricted_ascii: bool,
        progress: &'p mut (dyn Progress + 'p),
    ) -> Self {
        Self {
            bytecode,
            ast,
            progress,
            file_path,
            minimize_diffs,
            unrestricted_ascii,
            write_buffer: Vec::new(),
            indent_level: 0,
            prototype_data_left: 0,
        }
    }

    /// Port of `Lua::operator()`. Writes the Lua source into the internal
    /// buffer and returns it. The caller is responsible for choosing the
    /// output path and writing the bytes to disk.
    pub fn run(&mut self) -> Result<Vec<u8>, Error> {
        self.progress.start();
        let result = self.run_inner();
        // C++ erases the progress bar both on success and in the caller's
        // catch block; doing it here covers both paths.
        self.progress.end();
        match result {
            Ok(()) => {
                let mut buffer = std::mem::take(&mut self.write_buffer);
                buffer.shrink_to_fit();
                Ok(buffer)
            }
            Err(e) => Err(e),
        }
    }

    fn run_inner(&mut self) -> Result<(), Error> {
        self.prototype_data_left = self.bytecode.prototypes_total_size;
        self.write_header()?;

        if let Some(chunk) = self.ast.chunk {
            let block = self.ast.functions[chunk].borrow().block.clone();
            if !block.is_empty() {
                self.write_block(chunk, &block)?;
            }
            let prototype_size =
                self.ast.functions[chunk].borrow().prototype.prototype_size as u64;
            self.prototype_data_left =
                self.prototype_data_left.wrapping_sub(prototype_size);
        }

        self.progress.update(
            (self.bytecode.prototypes_total_size - self.prototype_data_left) as f64,
            self.bytecode.prototypes_total_size as f64,
        );

        Ok(())
    }

    /// Port of `Lua::write_header`.
    fn write_header(&mut self) -> Result<(), Error> {
        if !self.unrestricted_ascii {
            self.write_buffer.extend_from_slice(&UTF8_BOM);
        }
        let chunkname = self.bytecode.header.chunkname.clone();
        if chunkname.is_empty() {
            return Ok(());
        }
        self.write_str("-- chunkname: ");
        self.write_string(&chunkname)?;
        self.write_str(NEW_LINE);
        self.write_str(NEW_LINE);
        Ok(())
    }

    // --- statements ---

    /// Port of `Lua::write_block`.
    fn write_block(
        &mut self,
        function_idx: usize,
        block: &[Option<usize>],
    ) -> Result<(), Error> {
        if block.is_empty() {
            self.write_indent();
            self.write_str("-- block empty");
            self.write_str(NEW_LINE);
            return Ok(());
        }

        let mut previous_line_is_empty = true;
        let mut i = 0;

        while i < block.len() {
            // Blank-line grouping logic (port of the `switch` on the
            // previous statement's type).
            if !previous_line_is_empty {
                let prev_ty = self.stmt_ty(block[i - 1].unwrap());
                let cur_ty = self.stmt_ty(block[i].unwrap());
                previous_line_is_empty =
                    Self::blank_line_before(prev_ty, cur_ty, previous_line_is_empty);
                if previous_line_is_empty {
                    self.write_str(NEW_LINE);
                }
            }

            let stmt_idx = block[i].unwrap();
            let stmt_ty = self.stmt_ty(stmt_idx);

            match stmt_ty {
                StatementType::Return => {
                    self.write_indent();
                    if i + 1 != block.len() {
                        self.write_str("do ");
                    }
                    self.write_str("return");

                    let (exprs, multres) = self.stmt_assignment_exprs(stmt_idx);
                    if !exprs.is_empty() || multres.is_some() {
                        self.write_str(" ");
                        self.write_expression_list(&exprs, multres)?;
                    }

                    if i + 1 != block.len() {
                        self.write_str(" end");
                    }
                }
                StatementType::Goto => {
                    let label = self.ast.statements[stmt_idx].borrow().instruction.label;
                    let name = self.label_name(function_idx, label);
                    self.write_indent();
                    self.write_str("goto ");
                    self.write_str(&name);
                }
                StatementType::NumericFor => {
                    let (vars, exprs) = self.stmt_vars_exprs(stmt_idx);
                    let last_var = vars
                        .last()
                        .cloned()
                        .ok_or_else(|| self.writer_error("Numeric for has no variables"))?;
                    self.write_indent();
                    self.write_str("for ");
                    self.write_variable(&last_var, false)?;
                    self.write_str(" = ");
                    self.write_expression(self.expr_at(&exprs, 0)?, false)?;
                    self.write_str(", ");
                    self.write_expression(self.expr_at(&exprs, 1)?, false)?;
                    if exprs.len() == 3 {
                        self.write_str(", ");
                        self.write_expression(self.expr_at(&exprs, 2)?, false)?;
                    }
                    self.write_str(" do");
                    self.write_str(NEW_LINE);
                    self.indent_level += 1;
                    let inner = self.ast.statements[stmt_idx].borrow().block.clone();
                    self.write_block(function_idx, &inner)?;
                    self.indent_level -= 1;
                    self.write_indent();
                    self.write_str("end");
                }
                StatementType::GenericFor => {
                    let (vars, exprs) = self.stmt_vars_exprs(stmt_idx);
                    self.write_indent();
                    self.write_str("for ");
                    self.write_assignment(&vars, &exprs, " in ", false)?;
                    self.write_str(" do");
                    self.write_str(NEW_LINE);
                    self.indent_level += 1;
                    let inner = self.ast.statements[stmt_idx].borrow().block.clone();
                    self.write_block(function_idx, &inner)?;
                    self.indent_level -= 1;
                    self.write_indent();
                    self.write_str("end");
                }
                StatementType::Break => {
                    self.write_indent();
                    if i + 1 != block.len() {
                        self.write_str("do ");
                    }
                    self.write_str("break");
                    if i + 1 != block.len() {
                        self.write_str(" end");
                    }
                }
                StatementType::Declaration => {
                    if self.declaration_is_function_definition(stmt_idx) {
                        if !previous_line_is_empty {
                            self.write_str(NEW_LINE);
                        }
                        self.write_indent();
                        self.write_str("local function ");
                        let (vars, _) = self.stmt_vars_exprs(stmt_idx);
                        let last_var = vars
                            .last()
                            .cloned()
                            .ok_or_else(|| {
                                self.writer_error("Declaration has no variables")
                            })?;
                        self.write_variable(&last_var, false)?;
                        let fn_idx = self.stmt_function_expr(stmt_idx)?;
                        self.write_function_definition(fn_idx, false)?;

                        if i + 1 != block.len() {
                            self.write_str(NEW_LINE);
                            self.write_str(NEW_LINE);
                            previous_line_is_empty = true;
                            i += 1;
                            continue;
                        }
                    } else {
                        self.write_indent();
                        self.write_str("local ");
                        let (vars, exprs) = self.stmt_vars_exprs(stmt_idx);
                        self.write_assignment(&vars, &exprs, " = ", false)?;
                    }
                }
                StatementType::Assignment => {
                    if self.assignment_is_function_definition(stmt_idx) {
                        if !previous_line_is_empty {
                            self.write_str(NEW_LINE);
                        }
                        self.write_indent();
                        self.write_str("function ");

                        let (vars, _) = self.stmt_vars_exprs(stmt_idx);
                        let last_var = vars
                            .last()
                            .cloned()
                            .ok_or_else(|| {
                                self.writer_error("Assignment has no variables")
                            })?;
                        let fn_idx = self.stmt_function_expr(stmt_idx)?;
                        let is_method_style = {
                            let f = self.ast.functions[fn_idx].borrow();
                            last_var.ty == VariableType::TableIndex
                                && !f.parameter_names.is_empty()
                                && f.parameter_names[0] == "self"
                        };

                        if is_method_style {
                            // `function table:method(self, ...)`
                            let table_idx = last_var
                                .table
                                .ok_or_else(|| {
                                    self.writer_error("Method definition has no table")
                                })?;
                            let table_var = self.expr_variable(table_idx)?;
                            self.write_variable(&table_var, false)?;
                            self.write_str(":");
                            let method_name =
                                self.expr_constant_string(last_var.table_index.ok_or_else(
                                    || {
                                        self.writer_error(
                                            "Method definition has no table index",
                                        )
                                    },
                                )?)?;
                            self.write_str(&method_name);
                            self.write_function_definition(fn_idx, true)?;
                        } else {
                            self.write_variable(&last_var, false)?;
                            self.write_function_definition(fn_idx, false)?;
                        }

                        if i + 1 != block.len() {
                            self.write_str(NEW_LINE);
                            self.write_str(NEW_LINE);
                            previous_line_is_empty = true;
                            i += 1;
                            continue;
                        }
                    } else {
                        self.write_indent();
                        let (vars, exprs) = self.stmt_vars_exprs(stmt_idx);
                        self.write_assignment(&vars, &exprs, " = ", i != 0)?;
                    }
                }
                StatementType::FunctionCall => {
                    self.write_indent();
                    let fc = self.stmt_function_call(stmt_idx)?;
                    self.write_function_call(&fc, i != 0)?;
                }
                StatementType::If => {
                    self.write_indent();
                    self.write_str("if ");
                    let (_, exprs) = self.stmt_vars_exprs(stmt_idx);
                    self.write_expression(self.last_expr(&exprs)?, false)?;
                    self.write_str(" then");
                    self.write_str(NEW_LINE);
                    self.indent_level += 1;
                    let inner = self.ast.statements[stmt_idx].borrow().block.clone();
                    self.write_block(function_idx, &inner)?;
                    self.indent_level -= 1;
                    self.write_indent();

                    if i + 1 < block.len() {
                        let next_idx = block[i + 1].unwrap();
                        if self.stmt_ty(next_idx) == StatementType::Else {
                            i += 1;
                            let mut else_block =
                                self.ast.statements[next_idx].borrow().block.clone();

                            loop {
                                let front_ty = else_block
                                    .first()
                                    .and_then(|s| *s)
                                    .map(|s| self.stmt_ty(s));
                                let back_ty = else_block
                                    .last()
                                    .and_then(|s| *s)
                                    .map(|s| self.stmt_ty(s));

                                if else_block.len() == 1
                                    && front_ty == Some(StatementType::If)
                                {
                                    let if_idx = else_block[0].unwrap();
                                    self.write_elseif(function_idx, if_idx)?;
                                    break;
                                } else if else_block.len() == 2
                                    && front_ty == Some(StatementType::If)
                                    && back_ty == Some(StatementType::Else)
                                {
                                    let if_idx = else_block[0].unwrap();
                                    let else_idx = else_block[1].unwrap();
                                    self.write_elseif(function_idx, if_idx)?;
                                    else_block =
                                        self.ast.statements[else_idx].borrow().block.clone();
                                    continue;
                                } else {
                                    self.write_str("else");
                                    self.write_str(NEW_LINE);
                                    self.indent_level += 1;
                                    self.write_block(function_idx, &else_block)?;
                                    self.indent_level -= 1;
                                    self.write_indent();
                                    break;
                                }
                            }
                        }
                    }

                    self.write_str("end");
                }
                StatementType::While => {
                    self.write_indent();
                    self.write_str("while ");
                    let (_, exprs) = self.stmt_vars_exprs(stmt_idx);
                    self.write_expression(self.last_expr(&exprs)?, false)?;
                    self.write_str(" do");
                    self.write_str(NEW_LINE);
                    self.indent_level += 1;
                    let inner = self.ast.statements[stmt_idx].borrow().block.clone();
                    self.write_block(function_idx, &inner)?;
                    self.indent_level -= 1;
                    self.write_indent();
                    self.write_str("end");
                }
                StatementType::Repeat => {
                    self.write_indent();
                    self.write_str("repeat");
                    self.write_str(NEW_LINE);
                    self.indent_level += 1;
                    let inner = self.ast.statements[stmt_idx].borrow().block.clone();
                    self.write_block(function_idx, &inner)?;
                    self.indent_level -= 1;
                    self.write_indent();
                    self.write_str("until ");
                    let (_, exprs) = self.stmt_vars_exprs(stmt_idx);
                    self.write_expression(self.last_expr(&exprs)?, false)?;
                }
                StatementType::Do => {
                    self.write_indent();
                    self.write_str("do");
                    self.write_str(NEW_LINE);
                    self.indent_level += 1;
                    let inner = self.ast.statements[stmt_idx].borrow().block.clone();
                    self.write_block(function_idx, &inner)?;
                    self.indent_level -= 1;
                    self.write_indent();
                    self.write_str("end");
                }
                StatementType::Label => {
                    let label = self.ast.statements[stmt_idx].borrow().instruction.label;
                    let name = self.label_name(function_idx, label);
                    self.write_indent();
                    self.write_str("::");
                    self.write_str(&name);
                    self.write_str("::");
                }
                other => {
                    return Err(self.writer_error(&format!(
                        "Unhandled statement type in writer: {:?}",
                        other
                    )));
                }
            }

            self.write_str(NEW_LINE);
            previous_line_is_empty = false;
            i += 1;
        }

        Ok(())
    }

    /// Writes an `elseif` header plus its block (shared by the else-chain
    /// cases). The caller has already emitted `write_indent()`.
    fn write_elseif(
        &mut self,
        function_idx: usize,
        if_idx: usize,
    ) -> Result<(), Error> {
        self.write_str("elseif ");
        let (_, exprs) = self.stmt_vars_exprs(if_idx);
        self.write_expression(self.last_expr(&exprs)?, false)?;
        self.write_str(" then");
        self.write_str(NEW_LINE);
        self.indent_level += 1;
        let inner = self.ast.statements[if_idx].borrow().block.clone();
        self.write_block(function_idx, &inner)?;
        self.indent_level -= 1;
        self.write_indent();
        Ok(())
    }

    // --- expressions ---

    /// Port of `Lua::write_expression`.
    fn write_expression(
        &mut self,
        expression_idx: usize,
        use_parentheses: bool,
    ) -> Result<(), Error> {
        if use_parentheses {
            self.write_str("(");
        }

        // Clone the payload out so no borrow is held across recursion.
        let data = self.ast.expressions[expression_idx].borrow().data.clone();

        match data {
            ExpressionData::Constant(c) => {
                match c.ty {
                    ConstantKind::Nil => self.write_str("nil"),
                    ConstantKind::False => self.write_str("false"),
                    ConstantKind::True => self.write_str("true"),
                    ConstantKind::Number => self.write_number(c.number)?,
                    ConstantKind::CdataSigned => {
                        self.write_str(&c.signed_integer.to_string());
                        self.write_str("LL");
                    }
                    ConstantKind::CdataUnsigned => {
                        self.write_str(&c.unsigned_integer.to_string());
                        self.write_str("ULL");
                    }
                    ConstantKind::CdataImaginary => {
                        self.write_number(c.number)?;
                        self.write_str("i");
                    }
                    ConstantKind::String => {
                        self.write_str("\"");
                        self.write_string(&c.string)?;
                        self.write_str("\"");
                    }
                }
            }
            ExpressionData::Vararg { .. } => {
                self.write_str("...");
            }
            ExpressionData::Function(f) => {
                self.write_str("function");
                let fn_idx = f.ok_or_else(|| {
                    self.writer_error("Function expression has no function")
                })?;
                self.write_function_definition(fn_idx, false)?;
            }
            ExpressionData::Variable(v) => {
                self.write_variable(&v, false)?;
            }
            ExpressionData::FunctionCall(fc) => {
                self.write_function_call(&fc, false)?;
            }
            ExpressionData::Table(t) => {
                self.write_table(&t)?;
            }
            ExpressionData::BinaryOperation(op) => {
                self.write_binary_operation(*op)?;
            }
            ExpressionData::UnaryOperation(op) => {
                self.write_unary_operation(*op)?;
            }
        }

        if use_parentheses {
            self.write_str(")");
        }
        Ok(())
    }

    /// Port of the `AST_EXPRESSION_TABLE` case of `write_expression`.
    fn write_table(
        &mut self,
        t: &crate::ast::types::Table,
    ) -> Result<(), Error> {
        if t.constants_list.is_empty()
            && t.constants_fields.is_empty()
            && t.fields.is_empty()
            && t.multres_field.is_none()
        {
            self.write_str("{}");
            return Ok(());
        }

        self.write_str("{");
        self.write_str(NEW_LINE);
        self.indent_level += 1;
        self.write_indent();

        let mut next_list_index = 1usize;
        let mut next_field_index = 0usize;
        let mut is_first_field = true;

        if !t.constants_list.is_empty() {
            if let Some(first) = t.constants_list[0] {
                if !self.expr_is_nil(first) {
                    self.write_str("[0] = ");
                    self.write_expression(first, false)?;
                    is_first_field = false;
                }
            }
        }

        while t.multres_field.is_none() || next_list_index < t.multres_index as usize {
            // Direct (non-nil) list entry at the current array position.
            if next_list_index < t.constants_list.len() {
                if let Some(li) = t.constants_list[next_list_index] {
                    if !self.expr_is_nil(li) {
                        if !is_first_field {
                            self.write_str(",");
                            self.write_str(NEW_LINE);
                            self.write_indent();
                        }
                        self.write_expression(li, false)?;
                        is_first_field = false;
                        next_list_index += 1;
                        continue;
                    }
                }
            }

            // Look for a field whose key equals the current array position.
            let mut is_field_found = false;
            for i in next_field_index..t.fields.len() {
                let key = t.fields[i].key;
                let key_matches = match key {
                    Some(k) => {
                        let kd = self.ast.expressions[k].borrow().data.clone();
                        match kd {
                            ExpressionData::Constant(c) => {
                                // Skip unless this is a numeric key equal to the
                                // current array position (C++ lua.cpp:415-418).
                                c.ty != ConstantKind::Number
                                    || c.number != next_list_index as f64
                            }
                            _ => true,
                        }
                    }
                    None => true,
                };
                if key_matches {
                    continue;
                }

                is_field_found = true;
                // Emit the out-of-order fields before the matched one.
                while next_field_index < i {
                    if !is_first_field {
                        self.write_str(",");
                        self.write_str(NEW_LINE);
                        self.write_indent();
                    }
                    self.write_field(&t.fields[next_field_index])?;
                    is_first_field = false;
                    next_field_index += 1;
                }
                break;
            }

            if is_field_found {
                if !is_first_field {
                    self.write_str(",");
                    self.write_str(NEW_LINE);
                    self.write_indent();
                }

                if t.multres_field.is_none()
                    && next_field_index + 1 == t.fields.len()
                    && t.constants_fields.is_empty()
                    && (t.constants_list.is_empty()
                        || next_list_index + 1 >= t.constants_list.len())
                {
                    // Last field: parenthesize vararg / call values.
                    let value = t.fields[t.fields.len() - 1]
                        .value
                        .ok_or_else(|| {
                            self.writer_error("Table field has no value")
                        })?;
                    let value_ty = self.ast.expressions[value].borrow().ty;
                    let parenthesize = matches!(
                        value_ty,
                        ExpressionType::Vararg | ExpressionType::FunctionCall
                    );
                    self.write_expression(value, parenthesize)?;
                    next_list_index += 1;
                    next_field_index += 1;
                    break;
                }

                let value = t.fields[next_field_index]
                    .value
                    .ok_or_else(|| self.writer_error("Table field has no value"))?;
                self.write_expression(value, false)?;
                next_field_index += 1;
            } else if t.multres_field.is_none()
                && next_list_index >= t.constants_list.len()
            {
                break;
            } else {
                if !is_first_field {
                    self.write_str(",");
                    self.write_str(NEW_LINE);
                    self.write_indent();
                }
                self.write_str("nil");
            }

            is_first_field = false;
            next_list_index += 1;
        }

        // Remaining list entries get explicit `[i] = ` keys.
        for i in next_list_index..t.constants_list.len() {
            if let Some(li) = t.constants_list[i] {
                if self.expr_is_nil(li) {
                    continue;
                }
                if !is_first_field {
                    self.write_str(",");
                    self.write_str(NEW_LINE);
                    self.write_indent();
                }
                self.write_str(&format!("[{}] = ", i));
                self.write_expression(li, false)?;
                is_first_field = false;
            }
        }

        // Constant (name) fields.
        for i in 0..t.constants_fields.len() {
            if !is_first_field {
                self.write_str(",");
                self.write_str(NEW_LINE);
                self.write_indent();
            }
            self.write_field(&t.constants_fields[i])?;
            is_first_field = false;
        }

        // Remaining regular fields.
        for i in next_field_index..t.fields.len() {
            if !is_first_field {
                self.write_str(",");
                self.write_str(NEW_LINE);
                self.write_indent();
            }
            self.write_field(&t.fields[i])?;
            is_first_field = false;
        }

        if let Some(mr) = t.multres_field {
            if !is_first_field {
                self.write_str(",");
                self.write_str(NEW_LINE);
                self.write_indent();
            }
            self.write_expression(mr, false)?;
        }

        self.indent_level -= 1;
        if self.minimize_diffs {
            self.write_str(",");
        }
        self.write_str(NEW_LINE);
        self.write_indent();
        self.write_str("}");
        Ok(())
    }

    /// Writes a `key = value` table field.
    fn write_field(&mut self, field: &TableField) -> Result<(), Error> {
        let key = field.key.ok_or_else(|| self.writer_error("Table field has no key"))?;
        let value =
            field.value.ok_or_else(|| self.writer_error("Table field has no value"))?;

        let is_name = {
            let kd = self.ast.expressions[key].borrow().data.clone();
            matches!(&kd, ExpressionData::Constant(c) if c.is_name)
        };

        if is_name {
            let name = self.expr_constant_string(key)?;
            self.write_str(&name);
        } else {
            self.write_str("[");
            self.write_expression(key, false)?;
            self.write_str("]");
        }

        self.write_str(" = ");
        self.write_expression(value, false)?;
        Ok(())
    }

    /// Port of the `AST_EXPRESSION_BINARY_OPERATION` case.
    fn write_binary_operation(
        &mut self,
        op: crate::ast::types::BinaryOperation,
    ) -> Result<(), Error> {
        let left = op
            .left_operand
            .ok_or_else(|| self.writer_error("Binary operation has no left operand"))?;
        let right = op
            .right_operand
            .ok_or_else(|| self.writer_error("Binary operation has no right operand"))?;

        let operator_precedence = Self::precedence_of_binary(op.ty);
        let mut operand_precedence = self.operator_precedence(left);

        let mut parentheses = false;
        if operand_precedence == operator_precedence {
            if operand_precedence == 3 || operand_precedence == 7 {
                parentheses = true;
            }
        } else if operand_precedence < operator_precedence {
            parentheses = true;
        } else if operator_precedence == 7 {
            // Negative numeric literals on the left of `^` need parentheses.
            let ld = self.ast.expressions[left].borrow().data.clone();
            if let ExpressionData::Constant(c) = &ld {
                match c.ty {
                    ConstantKind::Number | ConstantKind::CdataImaginary => {
                        if c.number.to_bits() & DOUBLE_SIGN != 0 {
                            parentheses = true;
                        }
                    }
                    ConstantKind::CdataSigned => {
                        if c.signed_integer < 0 {
                            parentheses = true;
                        }
                    }
                    _ => {}
                }
            }
        }

        self.write_expression(left, parentheses)?;

        self.write_str(match op.ty {
            BinaryOp::Addition => " + ",
            BinaryOp::Subtraction => " - ",
            BinaryOp::Multiplication => " * ",
            BinaryOp::Division => " / ",
            BinaryOp::Exponentiation => "^",
            BinaryOp::Modulo => " % ",
            BinaryOp::Concatenation => " .. ",
            BinaryOp::LessThan => " < ",
            BinaryOp::LessEqual => " <= ",
            BinaryOp::GreaterThan => " > ",
            BinaryOp::GreaterEqual => " >= ",
            BinaryOp::Equal => " == ",
            BinaryOp::NotEqual => " ~= ",
            BinaryOp::And => " and ",
            BinaryOp::Or => " or ",
        });

        parentheses = false;
        let rd = self.ast.expressions[right].borrow().data.clone();
        if matches!(rd, ExpressionData::BinaryOperation(_)) {
            operand_precedence = self.operator_precedence(right);
            if operand_precedence == operator_precedence {
                if operand_precedence == 2 || operand_precedence == 4 || operand_precedence == 5 {
                    parentheses = true;
                }
            } else if operand_precedence < operator_precedence {
                parentheses = true;
            }
        }

        self.write_expression(right, parentheses)?;
        Ok(())
    }

    /// Port of the `AST_EXPRESSION_UNARY_OPERATION` case.
    fn write_unary_operation(
        &mut self,
        op: crate::ast::types::UnaryOperation,
    ) -> Result<(), Error> {
        let operand = op
            .operand
            .ok_or_else(|| self.writer_error("Unary operation has no operand"))?;

        let mut parentheses = self.operator_precedence(operand) < 6;

        match op.ty {
            UnaryOp::Minus => {
                if !parentheses {
                    let od = self.ast.expressions[operand].borrow().data.clone();
                    if let ExpressionData::UnaryOperation(inner) = &od {
                        if inner.ty == UnaryOp::Minus {
                            parentheses = true;
                        }
                    }
                }
                self.write_str("-");
            }
            UnaryOp::Not => {
                self.write_str("not ");
            }
            UnaryOp::Length => {
                self.write_str("#");
            }
        }

        self.write_expression(operand, parentheses)?;
        Ok(())
    }

    // --- variables and calls ---

    /// Port of `Lua::write_prefix_expression`.
    fn write_prefix_expression(
        &mut self,
        expression_idx: usize,
        is_line_start: bool,
    ) -> Result<(), Error> {
        let ty = self.ast.expressions[expression_idx].borrow().ty;
        match ty {
            ExpressionType::Variable => {
                let v = self.expr_variable(expression_idx)?;
                self.write_variable(&v, is_line_start)
            }
            ExpressionType::FunctionCall => {
                let fc = self.expr_function_call(expression_idx)?;
                self.write_function_call(&fc, is_line_start)
            }
            _ => {
                if is_line_start {
                    self.write_str(";");
                }
                self.write_expression(expression_idx, true)
            }
        }
    }

    /// Port of `Lua::write_variable`.
    fn write_variable(
        &mut self,
        variable: &Variable,
        is_line_start: bool,
    ) -> Result<(), Error> {
        match variable.ty {
            VariableType::Slot | VariableType::Upvalue => {
                let r = variable
                    .slot_scope
                    .ok_or_else(|| self.writer_error("Variable has no slot scope"))?;
                let name = self.scope_name(&r);
                if name.is_empty() {
                    if std::env::var("LJDEC_DEBUG_SCOPES").is_ok() {
                        let owner = self.ast.functions.get(r.owner);
                        if let Some(f) = owner {
                            let f = f.borrow();
                            let c = &f.slot_scope_collector;
                            eprintln!(
                                "WRITE-FAIL var_ty={:?} slot={} owner_fn={} level={} fn_id={} params={} framesize={} has_debug={} link={:?} resolved={:?}",
                                variable.ty,
                                variable.slot,
                                r.owner,
                                f.level,
                                f.id,
                                f.prototype.header.parameters,
                                f.prototype.header.framesize,
                                f.has_debug_info,
                                r.link,
                                c.resolve(&r).scope
                            );
                            eprintln!(
                                "  param_names={:?}",
                                f.parameter_names
                            );
                            for (li, l) in f.locals.iter().enumerate() {
                                eprintln!(
                                    "  local[{}] base={} begin={} end={} names={:?}",
                                    li,
                                    l.base_slot,
                                    l.scope_begin,
                                    l.scope_end,
                                    l.names
                                );
                            }
                            if let Some(sc) = c.scopes.get(c.resolve(&r).scope) {
                                let sc = sc.borrow();
                                eprintln!(
                                    "  scope26 name='{}' begin={} end={} usages={} merged={:?}",
                                    sc.name,
                                    sc.scope_begin,
                                    sc.scope_end,
                                    sc.usages,
                                    sc.merged_scopes
                                );
                            }
                        }
                    }
                    return Err(self.writer_error(
                        "Variable slot scope has no name",
                    ));
                }
                self.write_str(&name);
            }
            VariableType::Global => {
                self.write_str(&variable.name);
            }
            VariableType::TableIndex => {
                let table = variable
                    .table
                    .ok_or_else(|| self.writer_error("Table index has no table"))?;
                self.write_prefix_expression(table, is_line_start)?;

                let table_index = variable
                    .table_index
                    .ok_or_else(|| {
                        self.writer_error("Table index has no index expression")
                    })?;
                let is_name = {
                    let td = self.ast.expressions[table_index].borrow().data.clone();
                    matches!(&td, ExpressionData::Constant(c) if c.is_name)
                };
                if is_name {
                    let name = self.expr_constant_string(table_index)?;
                    self.write_str(".");
                    self.write_str(&name);
                    return Ok(());
                }

                self.write_str("[");
                self.write_expression(table_index, false)?;
                self.write_str("]");
            }
        }
        Ok(())
    }

    /// Port of `Lua::write_function_call`.
    fn write_function_call(
        &mut self,
        function_call: &FunctionCall,
        is_line_start: bool,
    ) -> Result<(), Error> {
        if function_call.is_method {
            // `prefix:method(args)` — the function expression is the
            // `table:method` variable.
            let func_idx = function_call
                .function
                .ok_or_else(|| self.writer_error("Function call has no function"))?;
            let v = self.expr_variable(func_idx)?;
            let table = v
                .table
                .ok_or_else(|| self.writer_error("Method call has no table"))?;
            self.write_prefix_expression(table, is_line_start)?;
            self.write_str(":");
            let method_name = self.expr_constant_string(
                v.table_index
                    .ok_or_else(|| self.writer_error("Method call has no method name"))?,
            )?;
            self.write_str(&method_name);
        } else {
            let func_idx = function_call
                .function
                .ok_or_else(|| self.writer_error("Function call has no function"))?;
            self.write_prefix_expression(func_idx, is_line_start)?;
        }

        self.write_str("(");
        self.write_expression_list(&function_call.arguments, function_call.multres_argument)?;
        self.write_str(")");
        Ok(())
    }

    /// Port of `Lua::write_assignment`.
    fn write_assignment(
        &mut self,
        variables: &[Variable],
        expressions: &[Option<usize>],
        separator: &str,
        is_line_start: bool,
    ) -> Result<(), Error> {
        for (i, v) in variables.iter().enumerate() {
            self.write_variable(v, if i != 0 { false } else { is_line_start })?;
            if i + 1 != variables.len() {
                self.write_str(", ");
            }
        }

        if expressions.is_empty() {
            return Ok(());
        }
        self.write_str(separator);

        for (i, e) in expressions.iter().enumerate() {
            let expression_idx = e
                .ok_or_else(|| self.writer_error("Assignment has a null expression"))?;

            if i + 1 != expressions.len() {
                self.write_expression(expression_idx, false)?;
                self.write_str(", ");
                continue;
            }

            if expressions.len() != variables.len() {
                let ty = self.ast.expressions[expression_idx].borrow().ty;
                match ty {
                    ExpressionType::Vararg => {
                        let data =
                            self.ast.expressions[expression_idx].borrow().data.clone();
                        if let ExpressionData::Vararg { return_count } = data {
                            if return_count == 1 {
                                self.write_expression(expression_idx, true)?;
                                continue;
                            }
                        }
                    }
                    ExpressionType::FunctionCall => {
                        let fc = self.expr_function_call(expression_idx)?;
                        if fc.return_count == 1 {
                            self.write_expression(expression_idx, true)?;
                            continue;
                        }
                    }
                    _ => {}
                }
            }

            self.write_expression(expression_idx, false)?;
        }
        Ok(())
    }

    /// Port of `Lua::write_expression_list`.
    fn write_expression_list(
        &mut self,
        expressions: &[Option<usize>],
        multres: Option<usize>,
    ) -> Result<(), Error> {
        for (i, e) in expressions.iter().enumerate() {
            let expression_idx = e
                .ok_or_else(|| self.writer_error("Expression list has a null entry"))?;

            if i + 1 != expressions.len() || multres.is_some() {
                self.write_expression(expression_idx, false)?;
                self.write_str(", ");
                continue;
            }

            let ty = self.ast.expressions[expression_idx].borrow().ty;
            if matches!(ty, ExpressionType::Vararg | ExpressionType::FunctionCall) {
                self.write_expression(expression_idx, true)?;
                continue;
            }

            self.write_expression(expression_idx, false)?;
        }

        if let Some(mr) = multres {
            self.write_expression(mr, false)?;
        }
        Ok(())
    }

    /// Port of `Lua::write_function_definition`.
    fn write_function_definition(
        &mut self,
        function_idx: usize,
        is_method: bool,
    ) -> Result<(), Error> {
        let (parameter_names, is_variadic) = {
            let f = self.ast.functions[function_idx].borrow();
            (f.parameter_names.clone(), f.is_variadic)
        };

        self.write_str("(");
        let start = if is_method { 1 } else { 0 };
        for i in start..parameter_names.len() {
            self.write_str(&parameter_names[i]);
            if i + 1 != parameter_names.len() || is_variadic {
                self.write_str(", ");
            }
        }
        if is_variadic {
            self.write_str("...");
        }
        self.write_str(")");
        self.write_str(NEW_LINE);
        self.indent_level += 1;

        let block = self.ast.functions[function_idx].borrow().block.clone();
        if !block.is_empty() {
            self.write_block(function_idx, &block)?;
        } else {
            self.write_indent();
            self.write_str("return");
            self.write_str(NEW_LINE);
        }

        self.indent_level -= 1;
        self.write_indent();
        self.write_str("end");

        let prototype_size =
            self.ast.functions[function_idx].borrow().prototype.prototype_size as u64;
        self.prototype_data_left =
            self.prototype_data_left.wrapping_sub(prototype_size);
        self.progress.update(
            (self.bytecode.prototypes_total_size - self.prototype_data_left) as f64,
            self.bytecode.prototypes_total_size as f64,
        );
        Ok(())
    }

    // --- numbers and strings ---

    /// Port of `Lua::write_number` (C `%g` formatting with round-trip
    /// fallback 15 → 16 → 17 significant digits).
    fn write_number(&mut self, number: f64) -> Result<(), Error> {
        let raw = number.to_bits();
        if (raw & DOUBLE_EXPONENT) == DOUBLE_EXPONENT {
            self.write_str(if raw & DOUBLE_SIGN != 0 { "-1e309" } else { "1e309" });
            return Ok(());
        }

        for precision in [15usize, 16, 17] {
            let s = Self::format_c_g(number, precision);
            if s.parse::<f64>() == Ok(number) {
                self.write_str(&s);
                return Ok(());
            }
        }

        Err(self.writer_error(
            "Failed to convert number to valid string",
        ))
    }

    /// Emulates C's `printf("%.*g", precision, number)` including trailing
    /// zero stripping.
    fn format_c_g(number: f64, precision: usize) -> String {
        if number == 0.0 {
            return if number.is_sign_negative() {
                "-0".to_string()
            } else {
                "0".to_string()
            };
        }

        let negative = number.is_sign_negative();
        let abs = number.abs();

        // Correctly rounded scientific notation with `precision - 1`
        // fractional digits.
        let sci = format!("{:.*e}", precision - 1, abs);
        let (mantissa_raw, exp_str) = match sci.split_once('e') {
            Some(parts) => parts,
            None => return sci,
        };
        let exp: i32 = exp_str.parse().unwrap_or(0);

        let mut mantissa = mantissa_raw.to_string();
        if mantissa.contains('.') {
            while mantissa.ends_with('0') {
                mantissa.pop();
            }
            if mantissa.ends_with('.') {
                mantissa.pop();
            }
        }

        let sign = if negative { "-" } else { "" };

        if exp < -4 || exp >= precision as i32 {
            // %e style: d[.ddd]e[+-]dd
            let esp = if exp < 0 { '-' } else { '+' };
            format!(
                "{}{}e{}{:02}",
                sign,
                mantissa,
                esp,
                exp.abs()
            )
        } else {
            // %f style with `precision - 1 - exp` fractional digits.
            let frac = (precision as i32 - 1 - exp).max(0) as usize;
            let mut s = format!("{:.*}", frac, abs);
            if s.contains('.') {
                while s.ends_with('0') {
                    s.pop();
                }
                if s.ends_with('.') {
                    s.pop();
                }
            }
            format!("{}{}", sign, s)
        }
    }

    /// Port of `Lua::write_string`.
    ///
    /// The C++ original iterates raw bytes. Strings in this port use the
    /// Latin-1 char mapping (one char per byte, established in
    /// `bytecode::read`), so `chars[i] as u32` reproduces the original byte
    /// value and pushing `value as u8` reproduces the original output bytes.
    fn write_string(&mut self, string: &str) -> Result<(), Error> {
        let chars: Vec<char> = string.chars().collect();
        let mut i = 0;

        while i < chars.len() {
            let value = chars[i] as u32;

            if self.unrestricted_ascii || (value & 0x80) == 0 {
                let printable = (chars[i] >= ' ' && chars[i] <= '~')
                    || (self.unrestricted_ascii && value >= 0x80);
                if printable {
                    if chars[i] == '"' || chars[i] == '\\' {
                        self.write_buffer.push(b'\\');
                    }
                    self.write_buffer.push(value as u8);
                    i += 1;
                    continue;
                }

                match chars[i] {
                    '\u{7}' => {
                        self.write_str("\\a");
                        i += 1;
                        continue;
                    }
                    '\u{8}' => {
                        self.write_str("\\b");
                        i += 1;
                        continue;
                    }
                    '\t' => {
                        self.write_str("\\t");
                        i += 1;
                        continue;
                    }
                    '\n' => {
                        self.write_str("\\n");
                        i += 1;
                        continue;
                    }
                    '\u{B}' => {
                        self.write_str("\\v");
                        i += 1;
                        continue;
                    }
                    '\u{C}' => {
                        self.write_str("\\f");
                        i += 1;
                        continue;
                    }
                    '\r' => {
                        self.write_str("\\r");
                        i += 1;
                        continue;
                    }
                    _ => {}
                }
                // Other control characters fall through to the \xNN escape.
            } else if (value & 0xE0) == 0xC0 {
                if i + 1 < chars.len() {
                    let v = (value << 8) | (chars[i + 1] as u32);
                    if (v & 0xC0) == 0x80 && v >= 0xC2A0 && v <= 0xDFBF {
                        self.write_buffer.push(value as u8);
                        self.write_buffer.push(chars[i + 1] as u8);
                        i += 2;
                        continue;
                    }
                }
            } else if (value & 0xF0) == 0xE0 {
                if i + 2 < chars.len() {
                    let v = (value << 16)
                        | ((chars[i + 1] as u32) << 8)
                        | (chars[i + 2] as u32);
                    if (v & 0xC0C0) == 0x8080
                        && ((v >= 0xE0A080 && v < 0xEDA080)
                            || (v > 0xEDBFBF && v <= 0xEFBFBF))
                    {
                        self.write_buffer.push(value as u8);
                        self.write_buffer.push(chars[i + 1] as u8);
                        self.write_buffer.push(chars[i + 2] as u8);
                        i += 3;
                        continue;
                    }
                }
            } else if (value & 0xF8) == 0xF0 {
                if i + 3 < chars.len() {
                    let v = (value << 24)
                        | ((chars[i + 1] as u32) << 16)
                        | ((chars[i + 2] as u32) << 8)
                        | (chars[i + 3] as u32);
                    if (v & 0xC0C0C0) == 0x808080
                        && v >= 0xF0908080
                        && v <= 0xF48FBFBF
                    {
                        self.write_buffer.push(value as u8);
                        self.write_buffer.push(chars[i + 1] as u8);
                        self.write_buffer.push(chars[i + 2] as u8);
                        self.write_buffer.push(chars[i + 3] as u8);
                        i += 4;
                        continue;
                    }
                }
            }

            self.write_str(&format!("\\x{:02X}", value));
            i += 1;
        }

        Ok(())
    }

    // --- helpers ---

    /// Port of `Lua::get_operator_precedence` for binary operation types.
    fn precedence_of_binary(ty: BinaryOp) -> u8 {
        match ty {
            BinaryOp::Exponentiation => 7,
            BinaryOp::Multiplication | BinaryOp::Division | BinaryOp::Modulo => 5,
            BinaryOp::Addition | BinaryOp::Subtraction => 4,
            BinaryOp::Concatenation => 3,
            BinaryOp::LessThan
            | BinaryOp::LessEqual
            | BinaryOp::GreaterThan
            | BinaryOp::GreaterEqual
            | BinaryOp::Equal
            | BinaryOp::NotEqual => 2,
            BinaryOp::And => 1,
            BinaryOp::Or => 0,
        }
    }

    /// Port of `Lua::get_operator_precedence` for an expression.
    fn operator_precedence(&self, expression_idx: usize) -> u8 {
        let data = self.ast.expressions[expression_idx].borrow().data.clone();
        match data {
            ExpressionData::BinaryOperation(op) => Self::precedence_of_binary(op.ty),
            ExpressionData::UnaryOperation(_) => 6,
            _ => 8,
        }
    }

    /// Port of the blank-line grouping `switch`.
    fn blank_line_before(
        prev_ty: crate::ast::types::StatementType,
        cur_ty: crate::ast::types::StatementType,
        previous_line_is_empty: bool,
    ) -> bool {
        use crate::ast::types::StatementType as S;
        match prev_ty {
            S::Return => previous_line_is_empty || cur_ty != S::Return,
            S::Goto | S::Break => {
                previous_line_is_empty || (cur_ty != S::Goto && cur_ty != S::Break)
            }
            S::Declaration => previous_line_is_empty || cur_ty != S::Declaration,
            S::Assignment => previous_line_is_empty || cur_ty != S::Assignment,
            S::FunctionCall => {
                previous_line_is_empty || cur_ty != S::FunctionCall
            }
            S::Label => previous_line_is_empty || cur_ty != S::Label,
            S::NumericFor | S::GenericFor | S::If | S::Else | S::While
            | S::Repeat | S::Do => true,
            _ => previous_line_is_empty,
        }
    }

    fn stmt_ty(&self, stmt_idx: usize) -> crate::ast::types::StatementType {
        self.ast.statements[stmt_idx].borrow().ty
    }

    fn label_name(&self, function_idx: usize, label: u32) -> String {
        if label == crate::ast::types::INVALID_ID {
            return String::new();
        }
        let f = &self.ast.functions[function_idx];
        let labels = f.borrow().labels.clone();
        labels
            .get(label as usize)
            .map(|l| l.name.clone())
            .unwrap_or_default()
    }

    fn scope_name(&self, r: &crate::ast::types::SlotScopeRef) -> String {
        let Some(f) = self.ast.functions.get(r.owner) else {
            return String::new();
        };
        let f = f.borrow();
        let collector = &f.slot_scope_collector;
        // C++ dereferences a `SlotScope**` that points at the scope object's
        // self pointer; merges rewrite that storage, so resolve through it.
        let resolved = match r.link {
            Some(l) => collector.slot_scopes.get(l).cloned().unwrap_or_else(|| r.clone()),
            None => r.clone(),
        };
        collector
            .scopes
            .get(resolved.scope)
            .map(|s| s.borrow().name.clone())
            .unwrap_or_default()
    }

    fn stmt_vars_exprs(
        &self,
        stmt_idx: usize,
    ) -> (Vec<Variable>, Vec<Option<usize>>) {
        let s = self.ast.statements[stmt_idx].borrow();
        (
            s.assignment.variables.clone(),
            s.assignment.expressions.clone(),
        )
    }

    fn stmt_assignment_exprs(
        &self,
        stmt_idx: usize,
    ) -> (Vec<Option<usize>>, Option<usize>) {
        let s = self.ast.statements[stmt_idx].borrow();
        (
            s.assignment.expressions.clone(),
            s.assignment.multres_return,
        )
    }

    fn last_expr(&self, exprs: &[Option<usize>]) -> Result<usize, Error> {
        exprs
            .last()
            .and_then(|e| *e)
            .ok_or_else(|| self.writer_error("Statement has no expression"))
    }

    fn expr_at(
        &self,
        exprs: &[Option<usize>],
        index: usize,
    ) -> Result<usize, Error> {
        exprs
            .get(index)
            .and_then(|e| *e)
            .ok_or_else(|| self.writer_error("Statement expression is missing"))
    }

    fn expr_variable(&self, expression_idx: usize) -> Result<Variable, Error> {
        let data = self.ast.expressions[expression_idx].borrow().data.clone();
        match data {
            ExpressionData::Variable(v) => Ok(*v),
            _ => Err(self.writer_error("Expression is not a variable")),
        }
    }

    fn expr_function_call(
        &self,
        expression_idx: usize,
    ) -> Result<FunctionCall, Error> {
        let data = self.ast.expressions[expression_idx].borrow().data.clone();
        match data {
            ExpressionData::FunctionCall(fc) => Ok(*fc),
            _ => Err(self.writer_error("Expression is not a function call")),
        }
    }

    fn expr_constant_string(&self, expression_idx: usize) -> Result<String, Error> {
        let data = self.ast.expressions[expression_idx].borrow().data.clone();
        match data {
            ExpressionData::Constant(c) => Ok(c.string),
            _ => Err(self.writer_error("Expression is not a constant")),
        }
    }

    fn expr_is_nil(&self, expression_idx: usize) -> bool {
        let data = self.ast.expressions[expression_idx].borrow().data.clone();
        matches!(&data, ExpressionData::Constant(c) if c.ty == ConstantKind::Nil)
    }

    /// The function referenced by a statement's single function-expression
    /// (used by the declaration / assignment function-definition cases).
    fn stmt_function_expr(&self, stmt_idx: usize) -> Result<usize, Error> {
        let s = self.ast.statements[stmt_idx].borrow();
        let expr_idx = s
            .assignment
            .expressions
            .last()
            .and_then(|e| *e)
            .ok_or_else(|| self.writer_error("Function definition has no expression"))?;
        let data = self.ast.expressions[expr_idx].borrow().data.clone();
        match data {
            ExpressionData::Function(f) => f
                .ok_or_else(|| {
                    self.writer_error("Function definition has no function")
                }),
            _ => Err(self.writer_error("Function definition is not a function")),
        }
    }

    fn stmt_function_call(&self, stmt_idx: usize) -> Result<FunctionCall, Error> {
        let s = self.ast.statements[stmt_idx].borrow();
        let expr_idx = s
            .assignment
            .expressions
            .last()
            .and_then(|e| *e)
            .ok_or_else(|| {
                self.writer_error("Function call statement has no expression")
            })?;
        let data = self.ast.expressions[expr_idx].borrow().data.clone();
        match data {
            ExpressionData::FunctionCall(fc) => Ok(*fc),
            _ => Err(self.writer_error("Function call statement is not a call")),
        }
    }

    /// Port of the `AST_STATEMENT_DECLARATION` `isFunctionDefinition`
    /// detection.
    fn declaration_is_function_definition(&self, stmt_idx: usize) -> bool {
        let s = self.ast.statements[stmt_idx].borrow();
        if s.assignment.variables.len() != 1 || s.assignment.expressions.len() != 1 {
            return false;
        }
        let expr_idx = match s.assignment.expressions[0] {
            Some(e) => e,
            None => return false,
        };
        let fn_idx = match self.ast.expressions[expr_idx].borrow().data.clone() {
            ExpressionData::Function(Some(f)) => f,
            _ => return false,
        };

        let var_scope_name = s
            .assignment
            .variables[0]
            .slot_scope
            .as_ref()
            .map(|r| self.scope_name(r))
            .unwrap_or_default();

        let f = self.ast.functions[fn_idx].borrow();
        if !f.assignment_slot_is_upvalue {
            // No upvalue of the function may share the local's name.
            for uv in &f.upvalues {
                if let Some(r) = uv.slot_scope {
                    if self.scope_name(&r) == var_scope_name {
                        return false;
                    }
                }
            }
            // Nor may any used global.
            for g in &f.used_globals {
                if *g == var_scope_name {
                    return false;
                }
            }
        }
        true
    }

    /// Port of the `AST_STATEMENT_ASSIGNMENT` `isFunctionDefinition` chain
    /// detection (method-style definitions like `function a.b:c()`).
    fn assignment_is_function_definition(&self, stmt_idx: usize) -> bool {
        let s = self.ast.statements[stmt_idx].borrow();
        if s.assignment.variables.len() != 1 || s.assignment.expressions.len() != 1 {
            return false;
        }
        let expr_idx = match s.assignment.expressions[0] {
            Some(e) => e,
            None => return false,
        };
        if !matches!(
            self.ast.expressions[expr_idx].borrow().data.clone(),
            ExpressionData::Function(_)
        ) {
            return false;
        }

        let mut variable = s.assignment.variables[0].clone();
        loop {
            match variable.ty {
                VariableType::Slot | VariableType::Upvalue | VariableType::Global => {
                    return true;
                }
                VariableType::TableIndex => {
                    let table_idx = match variable.table {
                        Some(t) => t,
                        None => return false,
                    };
                    let table_var = match self
                        .ast
                        .expressions[table_idx]
                        .borrow()
                        .data
                        .clone()
                    {
                        ExpressionData::Variable(v) => *v,
                        _ => return false,
                    };
                    let ti_idx = match variable.table_index {
                        Some(t) => t,
                        None => return false,
                    };
                    let is_name = matches!(
                        self.ast.expressions[ti_idx].borrow().data.clone(),
                        ExpressionData::Constant(c) if c.is_name
                    );
                    if !is_name {
                        return false;
                    }
                    variable = table_var;
                }
            }
        }
    }

    fn writer_error(&self, message: impl Into<String>) -> Error {
        Error::new(
            message,
            self.file_path.clone(),
            crate::DEBUG_INFO!("write"),
        )
    }

    fn write_str(&mut self, s: &str) {
        self.write_buffer.extend_from_slice(s.as_bytes());
    }

    /// Port of `Lua::write_indent`.
    fn write_indent(&mut self) {
        for _ in 0..self.indent_level {
            self.write_buffer.push(b'\t');
        }
    }
}
