//! AST construction.
//!
//! Rust port of `ast.h`/`ast.cpp`. The C++ original builds a graph of
//! `Statement`/`Function`/`Expression` nodes connected by raw pointers
//! (including self-referential `Expression**` open slots) and runs a series
//! of graph-rewriting passes over it. In Rust, nodes live in shared arenas
//! (`Vec`s of `Rc<RefCell<_>>`) inside [`Ast`]; references between nodes are
//! stored as `usize` indices, and the C++ `SlotScope**` shared-aliasing
//! indirection is carried by [`SlotScopeRef`].

mod build;
mod elim;
pub mod condition;
pub mod types;

pub use types::{
    BinaryOp, BinaryOperation, Constant, ConstantKind, ConstantType, ConditionData,
    Expression, ExpressionData, ExpressionType, Function, FunctionCall,
    InstructionData, Label, Local, SlotInfo, SlotScope, SlotScopeCollector,
    SlotScopeRef, Statement, StatementType, Table, TableField, UnaryOp,
    UnaryOperation, Upvalue, UpvalueInfo, UpvalueInfoType, UpvalueScope,
    Variable, VariableType, INVALID_ID,
};

use std::cell::RefCell;
use std::rc::Rc;

use crate::bytecode::{BC_F_FR2, BC_OP_JMP_BIAS, BC_UV_LOCAL, BC_VERSION_2, Prototype, TableConstant};
use crate::bytecode::BC_VAR;
use crate::error::Error;
use crate::progress::Progress;
#[allow(unused_imports)]
use crate::DEBUG_INFO;

use condition::{BuilderType, ConditionBuilder, ExpressionRef, NodeType};
use crate::bytecode::BC_OP;

/// An AST built from a bytecode file, port of `Ast`.
pub struct Ast {
    pub(crate) bytecode: Rc<crate::bytecode::Bytecode>,
    pub(crate) ignore_debug_info: bool,
    pub(crate) minimize_diffs: bool,
    pub(crate) is_fr2_enabled: bool,
    pub(crate) statements: Vec<Rc<RefCell<Statement>>>,
    pub(crate) functions: Vec<Rc<RefCell<Function>>>,
    pub(crate) expressions: Vec<Rc<RefCell<Expression>>>,
    pub(crate) prototype_data_left: u64,
    pub chunk: Option<usize>,
}

impl Ast {
    pub fn new(
        bytecode: Rc<crate::bytecode::Bytecode>,
        ignore_debug_info: bool,
        minimize_diffs: bool,
    ) -> Self {
        Self {
            bytecode,
            ignore_debug_info,
            minimize_diffs,
            is_fr2_enabled: false,
            statements: Vec::new(),
            functions: Vec::new(),
            expressions: Vec::new(),
            prototype_data_left: 0,
            chunk: None,
        }
    }

    /// Port of `Ast::operator()`: builds the whole AST.
    pub fn build(&mut self, progress: &mut dyn Progress) -> Result<(), Error> {
        progress.start();

        let chunk = match self.bytecode.main {
            Some(main_idx) => main_idx,
            None => {
                return Err(Error::new(
                    "Failed to link main prototype",
                    &self.bytecode.file_path,
                    DEBUG_INFO!(),
                ))
            }
        };

        let prototype = self.bytecode.prototypes[chunk].clone();
        self.chunk = Some(self.new_function(&prototype, 0));
        self.is_fr2_enabled =
            self.bytecode.header.version == BC_VERSION_2
                && (self.bytecode.header.flags & BC_F_FR2) != 0;
        self.prototype_data_left = self.bytecode.prototypes_total_size as u64;

        let mut function_counter = 0;
        self.build_functions(self.chunk.unwrap(), &mut function_counter);

        progress.end();
        Ok(())
    }

    /// Port of `new_function`.
    pub fn new_function(&mut self, prototype: &Prototype, level: u32) -> usize {
        let function =
            Function::new(Rc::new(prototype.clone()), level, self.ignore_debug_info);
        self.functions.push(function);
        let idx = self.functions.len() - 1;
        {
            let mut f = self.functions[idx].borrow_mut();
            f.slot_scope_collector.owner = idx;
            // The C++ `Function` constructor creates one scope per parameter
            // slot (no `scopeEnd` yet — that is filled in by
            // `build_slot_scopes`). Done here so the collector already knows
            // its `owner` when the scope refs are created.
            for i in 0..prototype.header.parameters {
                f.slot_scope_collector.slot_infos[i as usize].active_slot_scope =
                    Some(f.slot_scope_collector.new_slot_scope());
            }
        }
        idx
    }

    /// Port of `new_statement`.
    pub fn new_statement(&mut self, ty: StatementType) -> usize {
        self.statements.push(Rc::new(RefCell::new(Statement::new(ty))));
        self.statements.len() - 1
    }

    /// Port of `new_expression`.
    pub fn new_expression(&mut self, ty: ExpressionType) -> usize {
        self.expressions.push(Rc::new(RefCell::new(Expression::new(ty))));
        self.expressions.len() - 1
    }

    // --- expression factories (port of `new_*` in ast.cpp) ---

    pub fn new_slot(&mut self, slot: u8) -> usize {
        let expr = self.new_expression(ExpressionType::Variable);
        {
            let mut e = self.expressions[expr].borrow_mut();
            e.ty = ExpressionType::Variable;
            if let ExpressionData::Variable(variable) = &mut e.data {
                variable.ty = VariableType::Slot;
                variable.slot = slot;
            }
        }
        expr
    }

    pub fn new_literal(&mut self, literal: u8) -> usize {
        let expr = self.new_expression(ExpressionType::Constant);
        {
            let mut e = self.expressions[expr].borrow_mut();
            if let ExpressionData::Constant(c) = &mut e.data {
                c.ty = ConstantKind::Number;
                c.number = literal as f64;
            }
        }
        expr
    }

    pub fn new_signed_literal(&mut self, signed_literal: u16) -> usize {
        let expr = self.new_expression(ExpressionType::Constant);
        {
            let mut e = self.expressions[expr].borrow_mut();
            if let ExpressionData::Constant(c) = &mut e.data {
                c.ty = ConstantKind::Number;
                c.number = signed_literal as i16 as f64;
            }
        }
        expr
    }

    pub fn new_primitive(&mut self, primitive: u8) -> usize {
        let expr = self.new_expression(ExpressionType::Constant);
        let tag = match primitive {
            0 => ConstantKind::Nil,
            1 => ConstantKind::False,
            2 => ConstantKind::True,
            _ => {
                eprintln!(
                    "Assertion failed: invalid primitive {} ({})",
                    primitive, "new_primitive"
                );
                unreachable!()
            }
        };
        let mut e = self.expressions[expr].borrow_mut();
        if let ExpressionData::Constant(c) = &mut e.data {
            c.ty = tag;
        }
        expr
    }

    pub fn new_number(&mut self, function: &Rc<RefCell<Function>>, index: u16) -> usize {
        let expr = self.new_expression(ExpressionType::Constant);
        {
            let mut e = self.expressions[expr].borrow_mut();
            if let ExpressionData::Constant(c) = &mut e.data {
                c.ty = ConstantKind::Number;
            }
        }

        let nc = function.borrow().get_number_constant(index).clone();
        match nc.ty {
            crate::bytecode::BC_KNUM::Int => {
                let number = nc.integer as i32 as f64;
                let mut e = self.expressions[expr].borrow_mut();
                if let ExpressionData::Constant(c) = &mut e.data {
                    c.number = number;
                }
            }
            crate::bytecode::BC_KNUM::Num => {
                let number = f64::from_bits(nc.number);
                let mut e = self.expressions[expr].borrow_mut();
                if let ExpressionData::Constant(c) = &mut e.data {
                    c.number = number;
                }
                drop(e);
                let _ = self.check_special_number(expr, false);
            }
        }
        expr
    }

    pub fn new_string(&mut self, function: &Rc<RefCell<Function>>, index: u16) -> usize {
        let expr = self.new_expression(ExpressionType::Constant);
        let string = function.borrow().get_constant(index).string.clone();
        let mut e = self.expressions[expr].borrow_mut();
        if let ExpressionData::Constant(c) = &mut e.data {
            c.ty = ConstantKind::String;
            c.string = string;
        }
        expr
    }

    pub fn new_table(&mut self, function: &Rc<RefCell<Function>>, index: u16) -> usize {
        fn new_table_constant(ast: &mut Ast, constant: &TableConstant) -> usize {
            let expr = ast.new_expression(ExpressionType::Constant);
            let mut e = ast.expressions[expr].borrow_mut();
            if let ExpressionData::Constant(c) = &mut e.data {
                match constant.ty {
                    crate::bytecode::BC_KTAB::Nil => c.ty = ConstantKind::Nil,
                    crate::bytecode::BC_KTAB::False => c.ty = ConstantKind::False,
                    crate::bytecode::BC_KTAB::True => c.ty = ConstantKind::True,
                    crate::bytecode::BC_KTAB::Int => {
                        c.ty = ConstantKind::Number;
                        c.number = constant.integer as i32 as f64;
                    }
                    crate::bytecode::BC_KTAB::Num => {
                        c.ty = ConstantKind::Number;
                        c.number = f64::from_bits(constant.number);
                    }
                    crate::bytecode::BC_KTAB::Str => {
                        c.ty = ConstantKind::String;
                        c.string = constant.string.clone();
                    }
                }
            }
            drop(e);
            if constant.ty == crate::bytecode::BC_KTAB::Num {
                let _ = ast.check_special_number(expr, false);
            }
            expr
        }

        let expr = self.new_expression(ExpressionType::Table);

        let (array, table, minimize_diffs) = {
            let f = function.borrow();
            (
                f.get_constant(index).array.clone(),
                f.get_constant(index).table.clone(),
                self.minimize_diffs,
            )
        };

        let mut list: Vec<Option<usize>> = Vec::with_capacity(array.len());
        for a in &array {
            list.push(Some(new_table_constant(self, a)));
        }

        let mut constants_fields: Vec<TableField> = Vec::new();
        let mut fields: Vec<TableField> = Vec::new();

        if minimize_diffs {
            let mut false_field: Option<(usize, Option<usize>)> = None;
            let mut true_field: Option<(usize, Option<usize>)> = None;
            let mut number_fields: Vec<(f64, usize, Option<usize>)> = Vec::new();
            let mut string_fields: Vec<(String, usize, Option<usize>)> = Vec::new();

            for node in &table {
                let key = new_table_constant(self, &node.key);
                let key_const = self.expressions[key].borrow().data.clone();
                let key_tag = match &key_const {
                    ExpressionData::Constant(c) => c.ty,
                    _ => ConstantKind::Nil,
                };

                let value = new_table_constant(self, &node.value);

                match key_tag {
                    ConstantKind::False => {
                        false_field = Some((key, Some(value)));
                    }
                    ConstantKind::True => {
                        true_field = Some((key, Some(value)));
                    }
                    ConstantKind::Number => {
                        let number = match &key_const {
                            ExpressionData::Constant(c) => c.number,
                            _ => 0.0,
                        };
                        let position = number_fields
                            .iter()
                            .take_while(|f| f.0 > number)
                            .count();
                        number_fields.insert(position, (number, key, Some(value)));
                    }
                    ConstantKind::String => {
                        Self::check_valid_name(&mut self.expressions[key].borrow_mut().data);
                        let string = match &self.expressions[key].borrow().data {
                            ExpressionData::Constant(c) => c.string.clone(),
                            _ => String::new(),
                        };
                        let position = string_fields
                            .iter()
                            .take_while(|f| f.0 > string)
                            .count();
                        string_fields.insert(position, (string, key, Some(value)));
                    }
                    _ => {
                        eprintln!("Assertion failed: invalid table constant type");
                        unreachable!()
                    }
                }
            }

            if let Some((key, value)) = false_field {
                constants_fields.push(TableField {
                    key: Some(key),
                    value,
                });
            }
            if let Some((key, value)) = true_field {
                constants_fields.push(TableField {
                    key: Some(key),
                    value,
                });
            }
            for (_, key, value) in number_fields {
                constants_fields.push(TableField {
                    key: Some(key),
                    value,
                });
            }
            for (_, key, value) in string_fields {
                constants_fields.push(TableField {
                    key: Some(key),
                    value,
                });
            }
        } else {
            for node in &table {
                let key = new_table_constant(self, &node.key);
                let is_string = matches!(
                    &self.expressions[key].borrow().data,
                    ExpressionData::Constant(c) if c.ty == ConstantKind::String
                );
                if is_string {
                    Self::check_valid_name(&mut self.expressions[key].borrow_mut().data);
                }
                let value = new_table_constant(self, &node.value);
                constants_fields.push(TableField {
                    key: Some(key),
                    value: Some(value),
                });
            }
        }

        let mut e = self.expressions[expr].borrow_mut();
        if let ExpressionData::Table(t) = &mut e.data {
            t.constants_list = list;
            t.constants_fields = constants_fields;
            t.fields = fields;
        }
        expr
    }

    pub fn new_cdata(&mut self, function: &Rc<RefCell<Function>>, index: u16) -> usize {
        let expr = self.new_expression(ExpressionType::Constant);
        let (ty, cdata) = {
            let f = function.borrow();
            let c = f.get_constant(index);
            (c.ty, c.cdata)
        };
        {
            let mut e = self.expressions[expr].borrow_mut();
            if let ExpressionData::Constant(c) = &mut e.data {
                match ty {
                    crate::bytecode::BC_KGC::I64 => {
                        c.ty = ConstantKind::CdataSigned;
                        c.signed_integer = cdata as i64;
                    }
                    crate::bytecode::BC_KGC::U64 => {
                        c.ty = ConstantKind::CdataUnsigned;
                        c.unsigned_integer = cdata;
                    }
                    crate::bytecode::BC_KGC::Complex => {
                        c.ty = ConstantKind::CdataImaginary;
                        c.number = f64::from_bits(cdata);
                    }
                    _ => {
                        eprintln!("Assertion failed: invalid cdata constant type");
                    }
                }
            }
        }
        if ty == crate::bytecode::BC_KGC::Complex {
            let _ = self.check_special_number(expr, true);
        }
        expr
    }

    /// Port of `check_special_number`: converts a NaN/Inf constant into a
    /// `±1 / 0` binary operation.
    pub(crate) fn check_special_number(
        &mut self,
        expr: usize,
        is_cdata: bool,
    ) -> Result<(), Error> {
        let raw_double = {
            let e = self.expressions[expr].borrow();
            match &e.data {
                ExpressionData::Constant(c) => c.number.to_bits(),
                _ => return Ok(()),
            }
        };

        const DOUBLE_SIGN: u64 = 0x8000_0000_0000_0000;
        const DOUBLE_EXPONENT: u64 = 0x7FF0_0000_0000_0000;
        const DOUBLE_FRACTION: u64 = 0x000F_FFFF_FFFF_FFFF;

        if (raw_double & DOUBLE_EXPONENT) != DOUBLE_EXPONENT {
            return crate::error::assert(
                raw_double != DOUBLE_SIGN || is_cdata,
                "Number constant is negative zero",
                self.bytecode.file_path.clone(),
                DEBUG_INFO!(),
            );
        }
        crate::error::assert(
            (raw_double & DOUBLE_FRACTION) == 0,
            "Number constant is NaN",
            self.bytecode.file_path.clone(),
            DEBUG_INFO!(),
        )?;
        if is_cdata {
            return Ok(());
        }

        let left = self.new_expression(ExpressionType::Constant);
        {
            let mut e = self.expressions[left].borrow_mut();
            if let ExpressionData::Constant(c) = &mut e.data {
                c.ty = ConstantKind::Number;
                c.number = if raw_double & DOUBLE_SIGN != 0 {
                    -1.0
                } else {
                    1.0
                };
            }
        }
        let right = self.new_expression(ExpressionType::Constant);
        {
            let mut e = self.expressions[right].borrow_mut();
            if let ExpressionData::Constant(c) = &mut e.data {
                c.ty = ConstantKind::Number;
                c.number = 0.0;
            }
        }

        let mut e = self.expressions[expr].borrow_mut();
        e.ty = ExpressionType::BinaryOperation;
        e.data = ExpressionData::BinaryOperation(Box::new(BinaryOperation {
            ty: BinaryOp::Division,
            left_operand: Some(left),
            right_operand: Some(right),
        }));
        Ok(())
    }

    /// Port of `get_constant_type`.
    pub(crate) fn get_constant_type(&self, expr: usize) -> ConstantType {
        fn valid_number(raw_double: u64) -> bool {
            const DOUBLE_EXPONENT: u64 = 0x7FF0_0000_0000_0000;
            const DOUBLE_FRACTION: u64 = 0x000F_FFFF_FFFF_FFFF;
            const DOUBLE_NEGATIVE_ZERO: u64 = 0x8000_0000_0000_0000;
            if (raw_double & DOUBLE_EXPONENT) == DOUBLE_EXPONENT {
                (raw_double & DOUBLE_FRACTION) == 0
            } else {
                raw_double != DOUBLE_NEGATIVE_ZERO
            }
        }

        match &self.expressions[expr].borrow().data {
            ExpressionData::Constant(c) => match c.ty {
                ConstantKind::Nil => ConstantType::Nil,
                ConstantKind::False | ConstantKind::True | ConstantKind::String => {
                    ConstantType::Bool
                }
                ConstantKind::Number => ConstantType::Number,
                _ => ConstantType::Invalid,
            },
            ExpressionData::BinaryOperation(op) => {
                match op.ty {
                    BinaryOp::Addition
                    | BinaryOp::Subtraction
                    | BinaryOp::Multiplication
                    | BinaryOp::Division
                    | BinaryOp::Exponentiation
                    | BinaryOp::Modulo => {
                        let left = op.left_operand.map(|i| self.get_constant_type(i));
                        let right = op.right_operand.map(|i| self.get_constant_type(i));
                        if left != Some(ConstantType::Number)
                            || right != Some(ConstantType::Number)
                        {
                            return ConstantType::Invalid;
                        }
                        let l = match &self.expressions[op.left_operand.unwrap()].borrow().data {
                            ExpressionData::Constant(c) => c.number,
                            _ => 0.0,
                        };
                        let r = match &self.expressions[op.right_operand.unwrap()].borrow().data {
                            ExpressionData::Constant(c) => c.number,
                            _ => 0.0,
                        };
                        let number = match op.ty {
                            BinaryOp::Addition => l + r,
                            BinaryOp::Subtraction => l - r,
                            BinaryOp::Multiplication => l * r,
                            BinaryOp::Division => l / r,
                            BinaryOp::Exponentiation => l.powf(r),
                            _ => l % r,
                        };
                        if valid_number(number.to_bits()) {
                            ConstantType::Number
                        } else {
                            ConstantType::Invalid
                        }
                    }
                    _ => ConstantType::Invalid,
                }
            }
            ExpressionData::UnaryOperation(op) => match op.ty {
                UnaryOp::Not => {
                    if self.get_constant_type(op.operand.unwrap_or(0)) > ConstantType::Invalid
                    {
                        ConstantType::Bool
                    } else {
                        ConstantType::Invalid
                    }
                }
                UnaryOp::Minus => {
                    let operand = match op.operand {
                        Some(i) => i,
                        None => return ConstantType::Invalid,
                    };
                    match &self.expressions[operand].borrow().data {
                        ExpressionData::Constant(c) => match c.ty {
                            ConstantKind::Number => {
                                if !valid_number((-c.number).to_bits()) {
                                    ConstantType::Invalid
                                } else {
                                    ConstantType::Number
                                }
                            }
                            ConstantKind::CdataSigned
                            | ConstantKind::CdataUnsigned
                            | ConstantKind::CdataImaginary => ConstantType::Number,
                            _ => ConstantType::Invalid,
                        },
                        _ => ConstantType::Invalid,
                    }
                }
                _ => ConstantType::Invalid,
            },
            _ => ConstantType::Invalid,
        }
    }

    /// Port of `check_valid_name`: marks a string constant as a valid field name.
    pub(crate) fn check_valid_name(data: &mut ExpressionData) {
        let c = match data {
            ExpressionData::Constant(c) => c,
            _ => return,
        };
        const KEYWORDS: [&str; 21] = [
            "and", "break", "do", "else", "elseif", "end", "false",
            "for", "function", "if", "in", "local", "nil", "not",
            "or", "repeat", "return", "then", "true", "until", "while",
        ];

        if c.string.is_empty() || c.string.starts_with(|ch: char| (ch as u8) < b'A') {
            return;
        }

        for ch in c.string.chars() {
            let b = ch as u8;
            if b < b'0' {
                return;
            }
            match ch {
                ':' | ';' | '<' | '=' | '>' | '?' | '@' | '[' | '\\' | ']' | '^'
                | '`' | '{' | '|' | '}' | '~' | '\x7F' => return,
                _ => {}
            }
        }

        for keyword in KEYWORDS.iter() {
            if c.string == *keyword {
                return;
            }
        }

        c.is_name = true;
    }
}
