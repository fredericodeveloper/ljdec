//! AST building blocks: constants, expressions, statements, functions, scopes.
//!
//! Rust port of `building_blocks.h` + `function.h`. The C++ original stores
//! raw pointers (including a `union` payload per expression and the
//! self-referential `SlotScope**` indirection). In Rust, every node lives in
//! the `Ast` arena and cross-references are stored as `usize` indices
//! (`Option<usize>` = null pointer). The C++ `SlotScope**` (a
//! pointer-to-pointer used as a shared aliasing indirection) becomes
//! [`SlotScopeRef`]: `scope` is the index of the `SlotScope` node and
//! `link` is the index of the *storage slot* (in the collector's
//! `slot_scopes` arena) that holds a copy of the reference — i.e. the
//! C++ "pointer" itself.

use std::cell::RefCell;
use std::rc::Rc;

use crate::bytecode::{BC_OP, BC_PROTO_VARARG, Prototype};

pub const INVALID_ID: u32 = u32::MAX;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Port of `Ast::CONSTANT_TYPE`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum ConstantType {
    Invalid = 0,
    Nil = 1,
    Bool = 2,
    Number = 3,
}

/// Port of `Ast::AST_CONSTANT`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConstantKind {
    Nil,
    False,
    True,
    Number,
    CdataSigned,
    CdataUnsigned,
    CdataImaginary,
    String,
}

/// Port of `Ast::Constant` (the C++ union is flattened).
#[derive(Debug, Clone)]
pub struct Constant {
    pub ty: ConstantKind,
    /// Valid for `Number` / `CdataImaginary` (and the division-of-zero
    /// special case built by `check_special_number`).
    pub number: f64,
    /// Valid for `CdataSigned`.
    pub signed_integer: i64,
    /// Valid for `CdataUnsigned`.
    pub unsigned_integer: u64,
    pub string: String,
    pub is_name: bool,
}

impl Constant {
    pub fn new(ty: ConstantKind) -> Self {
        Self {
            ty,
            number: 0.0,
            signed_integer: 0,
            unsigned_integer: 0,
            string: String::new(),
            is_name: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Variables and slots
// ---------------------------------------------------------------------------

/// Port of `Ast::AST_VARIABLE`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VariableType {
    Slot,
    Upvalue,
    Global,
    TableIndex,
}

/// A reference to a [`SlotScope`], port of the C++ `SlotScope**`.
///
/// `scope` indexes the scope node; `link` indexes the storage slot (in the
/// collector's `slot_scopes` arena) that holds a copy of this reference —
/// the C++ "pointer" itself. `link == None` means no live copy (C++ null).
/// `owner` is the arena index of the [`Function`] whose collector owns the
/// scope node — needed to resolve scope names (the C++ raw pointers carry
/// this implicitly).
///
/// Two `SlotScopeRef`s are "equal" (the C++ `*a == *b`) when they refer to
/// the same scope node.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct SlotScopeRef {
    pub scope: usize,
    pub link: Option<usize>,
    pub owner: usize,
}

impl SlotScopeRef {
    pub fn is_null(&self) -> bool {
        self.link.is_none()
    }
}

/// Port of the C++ `Ast::BlockInfo` struct: a view of one statement block
/// plus the index of the statement being processed, chained to the enclosing
/// block view. Used for label lookups (`get_label_from_next_statement`,
/// `is_valid_block`) and the clean-up forward-declaration walk that cross
/// block boundaries.
#[derive(Clone, Copy)]
pub struct BlockInfo<'a> {
    pub block: &'a [Option<usize>],
    pub index: usize,
    pub previous: Option<&'a BlockInfo<'a>>,
}

impl<'a> BlockInfo<'a> {
    /// Builds a node for the current block at `index`, chained to `previous`.
    pub fn new(
        block: &'a [Option<usize>],
        index: usize,
        previous: Option<&'a BlockInfo<'a>>,
    ) -> Self {
        Self {
            block,
            index,
            previous,
        }
    }
}

/// Port of `Ast::Variable` (pointer fields become `Option<usize>`).
#[derive(Debug, Clone)]
pub struct Variable {
    pub ty: VariableType,
    pub slot: u8,
    pub slot_scope: Option<SlotScopeRef>,
    pub name: String,
    pub table: Option<usize>,
    pub table_index: Option<usize>,
    pub is_multres: bool,
    pub multres_index: u32,
}

impl Default for Variable {
    fn default() -> Self {
        Self {
            ty: VariableType::Slot,
            slot: 0,
            slot_scope: None,
            name: String::new(),
            table: None,
            table_index: None,
            is_multres: false,
            multres_index: 0,
        }
    }
}

// ---------------------------------------------------------------------------
// Expressions
// ---------------------------------------------------------------------------

/// Port of `Ast::FunctionCall`.
#[derive(Debug, Clone, Default)]
pub struct FunctionCall {
    pub function: Option<usize>,
    pub arguments: Vec<Option<usize>>,
    pub multres_argument: Option<usize>,
    pub is_method: bool,
    pub return_count: u8,
}

/// Port of `Ast::Table::Field`.
#[derive(Debug, Default, Clone)]
pub struct TableField {
    pub key: Option<usize>,
    pub value: Option<usize>,
}

/// Port of `Ast::Table` (including its `constants` aggregate).
#[derive(Debug, Clone, Default)]
pub struct Table {
    pub constants_list: Vec<Option<usize>>,
    pub constants_fields: Vec<TableField>,
    pub fields: Vec<TableField>,
    pub multres_index: u32,
    pub multres_field: Option<usize>,
}

/// Port of `Ast::AST_BINARY_OPERATION`.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum BinaryOp {
    #[default]
    Addition,
    Subtraction,
    Multiplication,
    Division,
    Exponentiation,
    Modulo,
    Concatenation,
    LessThan,
    LessEqual,
    GreaterThan,
    GreaterEqual,
    Equal,
    NotEqual,
    And,
    Or,
}

/// Port of `Ast::BinaryOperation`.
#[derive(Debug, Clone, Default)]
pub struct BinaryOperation {
    pub ty: BinaryOp,
    pub left_operand: Option<usize>,
    pub right_operand: Option<usize>,
}

/// Port of `Ast::AST_UNARY_OPERATION`.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum UnaryOp {
    #[default]
    Minus,
    Not,
    Length,
}

/// Port of `Ast::UnaryOperation`.
#[derive(Debug, Clone, Default)]
pub struct UnaryOperation {
    pub ty: UnaryOp,
    pub operand: Option<usize>,
}

/// Port of `Ast::AST_EXPRESSION`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExpressionType {
    Constant,
    Vararg,
    Function,
    Variable,
    FunctionCall,
    Table,
    BinaryOperation,
    UnaryOperation,
}

/// The payload of an [`Expression`], port of the C++ `Expression` union.
#[derive(Debug, Clone)]
pub enum ExpressionData {
    Constant(Box<Constant>),
    Vararg { return_count: u8 },
    Function(Option<usize>),
    Variable(Box<Variable>),
    FunctionCall(Box<FunctionCall>),
    Table(Box<Table>),
    BinaryOperation(Box<BinaryOperation>),
    UnaryOperation(Box<UnaryOperation>),
}

impl ExpressionData {
    /// Port of `Expression::set_type` (allocates the matching payload).
    pub fn new(ty: ExpressionType) -> Self {
        match ty {
            ExpressionType::Constant => {
                ExpressionData::Constant(Box::new(Constant::new(ConstantKind::Nil)))
            }
            ExpressionType::Vararg => ExpressionData::Vararg { return_count: 0 },
            ExpressionType::Function => ExpressionData::Function(None),
            ExpressionType::Variable => ExpressionData::Variable(Box::new(Variable::default())),
            ExpressionType::FunctionCall => ExpressionData::FunctionCall(Box::new(
                FunctionCall::default(),
            )),
            ExpressionType::Table => ExpressionData::Table(Box::new(Table::default())),
            ExpressionType::BinaryOperation => {
                ExpressionData::BinaryOperation(Box::new(BinaryOperation::default()))
            }
            ExpressionType::UnaryOperation => {
                ExpressionData::UnaryOperation(Box::new(UnaryOperation::default()))
            }
        }
    }
}

/// Port of `Ast::Expression`.
#[derive(Debug)]
pub struct Expression {
    pub ty: ExpressionType,
    pub data: ExpressionData,
}

impl Expression {
    pub fn new(ty: ExpressionType) -> Self {
        Self {
            ty,
            data: ExpressionData::new(ty),
        }
    }
}

// ---------------------------------------------------------------------------
// Statements
// ---------------------------------------------------------------------------

/// Port of `Ast::AST_STATEMENT`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StatementType {
    Empty,
    Instruction,
    Return,
    Condition,
    Goto,
    NumericFor,
    GenericFor,
    Loop,
    Break,
    Declaration,
    Assignment,
    FunctionCall,
    If,
    Else,
    While,
    Repeat,
    Do,
    Label,
}

/// The instruction part of a [`Statement`], port of `Statement::instruction`.
#[derive(Debug, Clone)]
pub struct InstructionData {
    pub ty: BC_OP,
    pub a: u8,
    pub b: u8,
    pub c: u8,
    pub d: u16,
    pub id: u32,
    pub target: u32,
    pub label: u32,
}

impl Default for InstructionData {
    fn default() -> Self {
        Self {
            ty: BC_OP::Invalid,
            a: 0,
            b: 0,
            c: 0,
            d: 0,
            id: INVALID_ID,
            target: INVALID_ID,
            label: INVALID_ID,
        }
    }
}

/// The condition part of a [`Statement`], port of `Statement::condition`.
#[derive(Debug, Clone, Default)]
pub struct ConditionData {
    pub allow_slot_swap: bool,
    pub swapped: bool,
}

/// The assignment part of a [`Statement`], port of `Statement::assignment`.
///
/// `open_slots` are *arena* indices of expressions (port of the C++
/// `std::vector<Expression**> openSlots`, which stored raw pointers into
/// the statement's own sub-tree).
#[derive(Debug)]
pub struct Assignment {
    pub is_potential_method: bool,
    pub is_table_constructor: bool,
    pub forward_declaration: bool,
    pub allowed_constant_type: ConstantType,
    pub variables: Vec<Variable>,
    pub expressions: Vec<Option<usize>>,
    pub open_slots: Vec<usize>,
    pub multres_return: Option<usize>,
}

impl Default for Assignment {
    fn default() -> Self {
        Self {
            is_potential_method: false,
            is_table_constructor: false,
            forward_declaration: false,
            allowed_constant_type: ConstantType::Number,
            variables: Vec::new(),
            expressions: Vec::new(),
            open_slots: Vec::new(),
            multres_return: None,
        }
    }
}

/// Port of `Ast::Statement`.
#[derive(Debug)]
pub struct Statement {
    pub ty: StatementType,
    pub instruction: InstructionData,
    pub function: Option<usize>,
    pub block: Vec<Option<usize>>,
    /// Index into `Function::locals` (port of `Local* locals`).
    pub locals: Option<usize>,
    pub condition: ConditionData,
    pub assignment: Assignment,
}

impl Statement {
    pub fn new(ty: StatementType) -> Self {
        Self {
            ty,
            instruction: InstructionData::default(),
            function: None,
            block: Vec::new(),
            locals: None,
            condition: ConditionData::default(),
            assignment: Assignment::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Locals and slot scopes
// ---------------------------------------------------------------------------

/// Port of `Ast::Local`.
#[derive(Debug, Clone)]
pub struct Local {
    pub names: Vec<String>,
    pub base_slot: u8,
    pub scope_begin: u32,
    pub scope_end: u32,
    pub exclude_block: bool,
}

impl Local {
    pub fn new() -> Self {
        Self {
            names: Vec::new(),
            base_slot: 0,
            scope_begin: INVALID_ID,
            scope_end: INVALID_ID,
            exclude_block: false,
        }
    }
}

impl Default for Local {
    fn default() -> Self {
        Self::new()
    }
}

/// Port of `Ast::SlotScope`.
///
/// The C++ class stores `SlotScope* slotScope = this` (a self pointer that
/// is the target of every aliased `SlotScope**`). Here `slot_scope` holds a
/// [`SlotScopeRef`] pointing at the storage slot that contains this node's
/// own reference, so `slot_scope.scope == <this scope's index>`.
#[derive(Debug)]
pub struct SlotScope {
    pub slot_scope: SlotScopeRef,
    pub merged_scopes: Vec<usize>,
    pub name: String,
    pub scope_begin: u32,
    pub scope_end: u32,
    pub usages: u32,
}

impl SlotScope {
    pub fn new() -> Self {
        Self {
            slot_scope: SlotScopeRef::default(),
            merged_scopes: Vec::new(),
            name: String::new(),
            scope_begin: INVALID_ID,
            scope_end: INVALID_ID,
            usages: 0,
        }
    }
}

// ---------------------------------------------------------------------------
// Functions and the slot-scope collector
// ---------------------------------------------------------------------------

/// Port of `Ast::Function::Upvalue`.
#[derive(Debug, Default, Clone)]
pub struct Upvalue {
    pub slot: u8,
    pub slot_scope: Option<SlotScopeRef>,
    pub is_local: bool,
}

/// Port of `Ast::Function::Label`.
#[derive(Debug, Default, Clone)]
pub struct Label {
    pub name: String,
    pub target: u32,
    pub jump_ids: Vec<u32>,
}

impl Label {
    pub fn new(target: u32) -> Self {
        Self {
            name: String::new(),
            target,
            jump_ids: Vec::new(),
        }
    }
}

/// Port of `Ast::Function` (owned by the `Ast` arena).
pub struct Function {
    pub prototype: Rc<Prototype>,
    pub is_variadic: bool,
    pub has_debug_info: bool,
    pub level: u32,
    pub id: u32,
    pub assignment_slot_is_upvalue: bool,
    pub locals: Vec<Local>,
    pub upvalues: Vec<Upvalue>,
    pub labels: Vec<Label>,
    pub parameter_names: Vec<String>,
    /// Port of `block` (arena indices of statements).
    pub block: Vec<Option<usize>>,
    /// Port of `childFunctions`.
    pub child_functions: Vec<usize>,
    /// Port of `usedGlobals` (`std::vector<const std::string*>` in C++).
    pub used_globals: Vec<String>,
    pub slot_scope_collector: SlotScopeCollector,
}

impl Function {
    pub fn new(
        prototype: Rc<Prototype>,
        level: u32,
        ignore_debug_info: bool,
    ) -> Rc<RefCell<Self>> {
        let is_variadic = (prototype.header.flags & BC_PROTO_VARARG) != 0;
        let has_debug_info = !ignore_debug_info && prototype.header.has_debug_info;

        let mut collector = SlotScopeCollector::new(
            prototype.header.framesize,
            prototype.header.parameters,
        );
        // NOTE: the per-parameter scopes the C++ constructor creates are set
        // up by `Ast::new_function` once the function's arena index (and thus
        // the collector's `owner`) is known.
        collector.previous_id = prototype.instructions.len() as u32;

        let function = Self {
            prototype,
            is_variadic,
            has_debug_info,
            level,
            id: 0,
            assignment_slot_is_upvalue: false,
            locals: Vec::new(),
            upvalues: Vec::new(),
            labels: Vec::new(),
            parameter_names: Vec::new(),
            block: Vec::new(),
            child_functions: Vec::new(),
            used_globals: Vec::new(),
            slot_scope_collector: collector,
        };

        Rc::new(RefCell::new(function))
    }

    /// Port of `get_constant` (constants are stored in reverse order).
    pub fn get_constant(&self, index: u16) -> &crate::bytecode::Constant {
        &self
            .prototype
            .constants
            [self.prototype.constants.len() - 1 - index as usize]
    }

    pub fn get_number_constant(&self, index: u16) -> &crate::bytecode::NumberConstant {
        &self.prototype.number_constants[index as usize]
    }

    /// Port of `add_jump` (keeps labels sorted by target).
    pub fn add_jump(&mut self, id: u32, target: u32) {
        for (i, label) in self.labels.iter_mut().enumerate() {
            if target > label.target {
                continue;
            }

            if target != label.target {
                let new_label = Label {
                    name: String::new(),
                    target,
                    jump_ids: Vec::new(),
                };
                self.labels.insert(i, new_label);
            }

            let label = &mut self.labels[i];
            for (j, jump_id) in label.jump_ids.iter().enumerate() {
                if id > *jump_id {
                    continue;
                }
                if id < *jump_id {
                    label.jump_ids.insert(j, id);
                }
                return;
            }

            label.jump_ids.push(id);
            return;
        }

        let mut label = Label::new(target);
        label.jump_ids.push(id);
        self.labels.push(label);
    }

    /// Port of `remove_jump`.
    pub fn remove_jump(&mut self, id: u32, target: u32) {
        for (i, label) in self.labels.iter().enumerate() {
            if label.target != target {
                continue;
            }
            for (j, jump_id) in label.jump_ids.iter().enumerate() {
                if *jump_id != id {
                    continue;
                }
                self.labels[i].jump_ids.remove(j);
                return;
            }
        }
    }

    /// Port of `get_label_from_id`.
    pub fn get_label_from_id(&self, id: u32) -> u32 {
        for (i, label) in self.labels.iter().enumerate().rev() {
            if label.target >= id && label.target == id {
                return i as u32;
            }
        }
        INVALID_ID
    }

    pub fn is_valid_label(&self, label: u32) -> bool {
        label != INVALID_ID && !self.labels[label as usize].jump_ids.is_empty()
    }

    /// Port of `get_scope_begin_from_label`.
    pub fn get_scope_begin_from_label(&self, label: u32, scope_end: u32) -> u32 {
        let mut scope_begin = self.labels[label as usize].target.wrapping_sub(1);

        for (i, l) in self.labels.iter().enumerate().skip(label as usize) {
            if l.target > scope_end {
                break;
            }
            if !l.jump_ids.is_empty() && l.jump_ids[0] <= scope_begin {
                scope_begin = l.jump_ids[0].wrapping_sub(1);
            }
        }

        scope_begin
    }

    /// Port of `get_scope_end_from_label`.
    pub fn get_scope_end_from_label(&self, label: u32) -> u32 {
        let mut scope_end = self.labels[label as usize].target;

        for (i, l) in self.labels.iter().enumerate().skip(label as usize) {
            if l.target > scope_end {
                break;
            }
            if !l.jump_ids.is_empty() && *l.jump_ids.last().unwrap() > scope_end {
                scope_end = *l.jump_ids.last().unwrap();
            }
        }

        scope_end
    }

    /// Port of `is_valid_block_range`.
    pub fn is_valid_block_range(
        &self,
        block_begin: u32,
        block_end: u32,
        ignore_front_label: bool,
    ) -> bool {
        for (i, l) in self.labels.iter().enumerate().rev() {
            if l.target < block_begin {
                break;
            }
            if l.target <= block_end
                && !l.jump_ids.is_empty()
                && ((*l.jump_ids.first().unwrap() < block_begin)
                    && (l.target != block_begin || !ignore_front_label))
                || (l.target <= block_end
                    && !l.jump_ids.is_empty()
                    && *l.jump_ids.last().unwrap() > block_end)
            {
                return false;
            }
        }
        true
    }
}

/// Port of `Ast::Function::SlotScopeCollector`.
pub struct SlotScopeCollector {
    /// Arena index of the owning [`Function`]; stamped onto every new
    /// [`SlotScopeRef`] so scope nodes can be resolved back to their owner
    /// (e.g. by the Lua writer).
    pub owner: usize,
    pub upvalue_infos: Vec<UpvalueInfo>,
    pub upvalue_scopes: Vec<UpvalueScope>,
    pub slot_infos: Vec<SlotInfo>,
    /// Storage slots: each entry is a `SlotScopeRef` copy. A scope's own
    /// node is at `scopes[ref.scope]`; `ref.link` is the storage slot index
    /// of this copy (the C++ "pointer" target).
    pub slot_scopes: Vec<SlotScopeRef>,
    pub scopes: Vec<Rc<RefCell<SlotScope>>>,
    pub previous_id: u32,
}

/// Port of `SlotScopeCollector::UpvalueInfo::TYPE`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UpvalueInfoType {
    Jump,
    Upvalues,
    UpvalueClose,
}

/// Port of `SlotScopeCollector::UpvalueInfo`.
#[derive(Debug, Clone)]
pub struct UpvalueInfo {
    pub ty: UpvalueInfoType,
    pub id: u32,
    pub target: u32,
    pub upvalues: Vec<u8>,
    pub base_slot: u8,
}

impl UpvalueInfo {
    fn new(ty: UpvalueInfoType, id: u32) -> Self {
        Self {
            ty,
            id,
            target: INVALID_ID,
            upvalues: Vec::new(),
            base_slot: 0,
        }
    }
}

/// Port of `SlotScopeCollector::UpvalueScope`.
#[derive(Debug, Clone, Copy)]
pub struct UpvalueScope {
    pub slot: u8,
    pub min_scope_begin: u32,
    pub min_scope_end: u32,
}

impl UpvalueScope {
    pub fn new(slot: u8, min_scope_begin: u32, min_scope_end: u32) -> Self {
        Self {
            slot,
            min_scope_begin,
            min_scope_end,
        }
    }
}

/// Port of `SlotScopeCollector::SlotInfo`.
#[derive(Debug)]
pub struct SlotInfo {
    pub is_parameter: bool,
    /// The active scope, or `None` when no scope is open (C++ null
    /// `SlotScope**`).
    pub active_slot_scope: Option<SlotScopeRef>,
    pub min_scope_begin: u32,
    /// Storage slots holding references to this slot's scopes.
    pub slot_scopes: Vec<usize>,
}

impl SlotInfo {
    pub fn new() -> Self {
        Self {
            is_parameter: false,
            active_slot_scope: None,
            min_scope_begin: INVALID_ID,
            slot_scopes: Vec::new(),
        }
    }
}

impl SlotScopeCollector {
    /// Creates the collector with one `SlotInfo` per slot in `framesize`.
    /// Parameter slots get their scopes opened by the `Function`
    /// constructor (matching the C++).
    pub fn new(framesize: u8, parameters: u8) -> Self {
        Self {
            owner: 0,
            upvalue_infos: Vec::new(),
            upvalue_scopes: Vec::new(),
            slot_infos: (0..framesize)
                .map(|i| {
                    let mut info = SlotInfo::new();
                    if i < parameters {
                        info.is_parameter = true;
                    }
                    info
                })
                .collect(),
            slot_scopes: Vec::new(),
            scopes: Vec::new(),
            previous_id: INVALID_ID,
        }
    }

    /// Port of `new_slot_scope`.
    ///
    /// Creates a scope node plus its storage slot and returns a reference
    /// whose `link` points at the storage slot.
    pub fn new_slot_scope(&mut self) -> SlotScopeRef {
        let scope_index = self.scopes.len();
        self.scopes.push(Rc::new(RefCell::new(SlotScope::new())));

        let link = self.slot_scopes.len();
        let ref_ = SlotScopeRef {
            scope: scope_index,
            link: Some(link),
            owner: self.owner,
        };
        self.slot_scopes.push(ref_);

        // The node's own `slot_scope` is a reference to itself, matching the
        // C++ `SlotScope* slotScope = this`.
        self.scopes[scope_index]
            .borrow_mut()
            .slot_scope = ref_;

        ref_
    }

    /// Port of `add_upvalue_info` (keeps infos sorted by `id`).
    pub fn add_upvalue_info(&mut self, id: u32, ty: UpvalueInfoType) -> usize {
        for (i, info) in self.upvalue_infos.iter().enumerate() {
            if id > info.id {
                continue;
            }
            self.upvalue_infos.insert(i, UpvalueInfo::new(ty, id));
            return i;
        }

        self.upvalue_infos.push(UpvalueInfo::new(ty, id));
        self.upvalue_infos.len() - 1
    }

    pub fn add_upvalues(&mut self, id: u32, upvalues: Vec<u8>) {
        let index = self.add_upvalue_info(id, UpvalueInfoType::Upvalues);
        self.upvalue_infos[index].upvalues = upvalues;
    }

    pub fn add_jump(&mut self, id: u32, target: u32) {
        let index = self.add_upvalue_info(id, UpvalueInfoType::Jump);
        self.upvalue_infos[index].target = target;
    }

    pub fn add_upvalue_close(&mut self, id: u32, target: u32, base_slot: u8) {
        let index = self.add_upvalue_info(id, UpvalueInfoType::UpvalueClose);
        self.upvalue_infos[index].target = target;
        self.upvalue_infos[index].base_slot = base_slot;
    }

    /// Port of `add_loop`.
    pub fn add_loop(&mut self, id: u32, target: u32) {
        let mut index = self.add_upvalue_info(id, UpvalueInfoType::Jump);
        self.upvalue_infos[index].target = target;

        loop {
            index += 1;
            if index < self.upvalue_infos.len() && self.upvalue_infos[index].id < target {
                continue;
            }
            break;
        }

        self.upvalue_infos.insert(
            index,
            UpvalueInfo {
                ty: UpvalueInfoType::Jump,
                id: target.wrapping_sub(1),
                target: id,
                upvalues: Vec::new(),
                base_slot: 0,
            },
        );
    }

    /// Port of `add_upvalue_scope` (keeps scopes sorted by `minScopeEnd`).
    pub fn add_upvalue_scope(
        &mut self,
        slot: u8,
        min_scope_begin: u32,
        min_scope_end: u32,
    ) {
        for (i, scope) in self.upvalue_scopes.iter().enumerate() {
            if min_scope_end > scope.min_scope_end {
                continue;
            }
            self.upvalue_scopes
                .insert(i, UpvalueScope::new(slot, min_scope_begin, min_scope_end));
            return;
        }

        self.upvalue_scopes
            .push(UpvalueScope::new(slot, min_scope_begin, min_scope_end));
    }

    /// Port of `build_upvalue_scopes`.
    ///
    /// The C++ `switch` in the inner loop has fall-throughs:
    /// `UPVALUE_CLOSE` (when not taken) falls into `JUMP`, and inside the
    /// reverse scan `UPVALUE_CLOSE` (when not taken) falls into `JUMP`
    /// while `UPVALUES` is a `continue`.
    pub fn build_upvalue_scopes(&mut self) {
        for i in (0..self.upvalue_infos.len()).rev() {
            if self.upvalue_infos[i].ty != UpvalueInfoType::Upvalues {
                continue;
            }

            for j in (0..self.upvalue_infos[i].upvalues.len()).rev() {
                let upvalue = self.upvalue_infos[i].upvalues[j];
                let mut index = i;
                let mut min_scope_begin = self.upvalue_infos[i].id;
                let mut min_scope_end = self.upvalue_infos[i].id;

                for k in (i + 1)..self.upvalue_infos.len() {
                    // C++ `switch` fall-through: UPVALUE_CLOSE falls into
                    // JUMP when not taken; UPVALUES is `default: continue`.
                    let mut kind = self.upvalue_infos[k].ty;
                    if kind == UpvalueInfoType::UpvalueClose {
                        if upvalue >= self.upvalue_infos[k].base_slot {
                            if min_scope_end > self.upvalue_infos[k].id {
                                continue;
                            }
                            min_scope_end = self.upvalue_infos[k].id;
                            break;
                        }
                        kind = UpvalueInfoType::Jump;
                    }

                    match kind {
                        UpvalueInfoType::Jump => {
                            if min_scope_end < self.upvalue_infos[k].target {
                                min_scope_end = self.upvalue_infos[k].target;
                            } else if min_scope_begin >= self.upvalue_infos[k].target {
                                min_scope_begin = self.upvalue_infos[k].target.wrapping_sub(1);

                                let mut l = index;
                                loop {
                                    if min_scope_begin < self.upvalue_infos[l].id {
                                        let mut lkind = self.upvalue_infos[l].ty;
                                        if lkind == UpvalueInfoType::UpvalueClose {
                                            if upvalue >= self.upvalue_infos[l].base_slot {
                                                // `continue` the for-loop
                                                // (l-- in C++); in the
                                                // Rust rewrite this means:
                                                // do NOT break, just
                                                // decrement l.
                                            } else {
                                                lkind = UpvalueInfoType::Jump;
                                            }
                                        }
                                        match lkind {
                                            UpvalueInfoType::Jump => {
                                                if min_scope_end
                                                    < self.upvalue_infos[l].target
                                                {
                                                    min_scope_end =
                                                        self.upvalue_infos[l].target;
                                                } else if min_scope_begin
                                                    >= self.upvalue_infos[l].target
                                                {
                                                    min_scope_begin = self
                                                        .upvalue_infos[l]
                                                        .target
                                                        .wrapping_sub(1);
                                                }
                                            }
                                            _ => {}
                                        }
                                    } else {
                                        break;
                                    }
                                    index = l;
                                    l = l.wrapping_sub(1);
                                }
                            }
                            break;
                        }
                        _ => {
                            continue;
                        }
                    }
                }

                self.add_upvalue_scope(upvalue, min_scope_begin, min_scope_end);
            }
        }
    }

    /// Port of C++'s live `(*SlotScope**)` dereference.
    ///
    /// Variables hold *copies* of references; when scopes merge, the storage
    /// slots those copies point at are redirected to the surviving scope.
    /// Every read or write of scope data taken from a variable reference must
    /// therefore go through the resolved reference.
    pub fn resolve(&self, r: &SlotScopeRef) -> SlotScopeRef {
        match r.link {
            Some(l) => self.slot_scopes.get(l).cloned().unwrap_or_else(|| r.clone()),
            None => r.clone(),
        }
    }

    /// Port of `begin_scope`.
    pub fn begin_scope(&mut self, slot: u8, id: u32) {
        if self.slot_infos[slot as usize].active_slot_scope.is_some() {
            return;
        }
        let scope_ref = self.new_slot_scope();
        self.slot_infos[slot as usize].slot_scopes.push(scope_ref.link.unwrap());
        self.slot_infos[slot as usize].active_slot_scope = Some(scope_ref);
        self.scopes[scope_ref.scope].borrow_mut().scope_end = id;
    }

    /// Port of `begin_upvalue_scopes`.
    pub fn begin_upvalue_scopes(&mut self, id: u32) {
        while let Some(scope) = self.upvalue_scopes.last().cloned() {
            if scope.min_scope_end >= id {
                if scope.min_scope_begin <= id {
                    self.begin_scope(scope.slot, id);
                    self.extend_scope(scope.slot, scope.min_scope_begin);
                }
                self.upvalue_scopes.pop();
            } else {
                break;
            }
        }
    }

    /// Port of `add_to_scope`.
    pub fn add_to_scope(&mut self, slot: u8, slot_scope: &mut SlotScopeRef, id: u32) {
        self.begin_scope(slot, id);
        let active = self.slot_infos[slot as usize]
            .active_slot_scope
            .expect("active slot scope");
        *slot_scope = active;
        self.scopes[active.scope].borrow_mut().usages += 1;
    }

    /// Port of `close_scope`.
    pub fn close_scope(&mut self, slot: u8, slot_scope: &mut SlotScopeRef, id: u32) {
        let needs_add = self.slot_infos[slot as usize].is_parameter
            || (self.slot_infos[slot as usize].min_scope_begin != INVALID_ID
                && self.slot_infos[slot as usize].min_scope_begin < id);
        if needs_add {
            self.add_to_scope(slot, slot_scope, id);
            return;
        }
        self.begin_scope(slot, id);
        let active = self.slot_infos[slot as usize]
            .active_slot_scope
            .expect("active slot scope");
        *slot_scope = active;
        self.scopes[active.scope].borrow_mut().scope_begin = id;
        self.slot_infos[slot as usize].active_slot_scope = None;
        self.slot_infos[slot as usize].min_scope_begin = INVALID_ID;
    }

    /// Port of `extend_scope`.
    pub fn extend_scope(&mut self, slot: u8, id: u32) {
        let info = &mut self.slot_infos[slot as usize];
        if !info.is_parameter
            && info.active_slot_scope.is_some()
            && (info.min_scope_begin == INVALID_ID || info.min_scope_begin > id)
        {
            info.min_scope_begin = id;
        }
    }

    pub fn extend_scopes(&mut self, id: u32) {
        for i in 0..self.slot_infos.len() {
            self.extend_scope(i as u8, id);
        }
    }

    /// Port of `merge_scopes`.
    pub fn merge_scopes(&mut self, id: u32) {
        for i in (0..self.slot_infos.len()).rev() {
            let info = &mut self.slot_infos[i];
            if info.is_parameter || info.active_slot_scope.is_none() {
                continue;
            }
            let active = info
                .active_slot_scope
                .expect("active slot scope");

            // C++: `for (j = slotScopes.size() - 1; j-- && (slotScopes[j])->scopeBegin <= id;)`.
            // The post-decrement in the condition means the first index processed
            // is `size - 2`; the active scope lives at index `size - 1` and is
            // never merged into itself. With fewer than two scopes the body never
            // runs.
            if info.slot_scopes.len() >= 2 {
                let mut j = info.slot_scopes.len() - 2;
                loop {
                    let old_storage = info.slot_scopes[j];
                    let old = self.slot_scopes[old_storage].scope;
                    if self.scopes[old].borrow().scope_begin <= id {
                        let (old_end, old_usages, old_merged) = {
                            let s = &self.scopes[old];
                            let s = s.borrow();
                            (s.scope_end, s.usages, s.merged_scopes.clone())
                        };

                        {
                            let a = &mut self.scopes[active.scope].borrow_mut();
                            a.scope_end = old_end;
                            a.usages += old_usages + 1;
                        }

                        // C++: `for (k = old->mergedScopes.size(); k--;)
                        //          *old->mergedScopes[k] = *active;`
                        // Redirect each previously merged scope's storage so
                        // variables referencing it resolve to `active`.
                        // Storage index == scope index, so the merged entries
                        // are directly usable as storage indices.
                        for k in 0..old_merged.len() {
                            let merged_storage = old_merged[k];
                            self.slot_scopes[merged_storage] =
                                self.scopes[active.scope].borrow().slot_scope;
                        }
                        {
                            let a = &mut self.scopes[active.scope].borrow_mut();
                            a.merged_scopes = old_merged;
                            a.merged_scopes.push(old);
                        }
                        // The old storage slot now points at the active scope.
                        self.slot_scopes[old_storage] =
                            self.scopes[active.scope].borrow().slot_scope;
                        info.slot_scopes.remove(j);
                    } else {
                        break;
                    }
                    if j == 0 {
                        break;
                    }
                    j -= 1;
                }
            }

            if self.scopes[active.scope].borrow().scope_end < id {
                self.scopes[active.scope].borrow_mut().scope_end = id;
            }
        }
    }

    pub fn assert_scopes_closed(&self) -> bool {
        for i in 0..self.slot_infos.len() {
            if !self.slot_infos[i].is_parameter
                && self.slot_infos[i].active_slot_scope.is_some()
            {
                return false;
            }
        }
        true
    }

    /// Port of `remove_scope`.
    ///
    /// C++ compares `SlotScope**` pointer identities (the storage addresses);
    /// the equivalent here is comparing storage indices against the
    /// reference's `link` — the stored reference value may have been
    /// redirected by merges, but the slot it lives in never moves.
    pub fn remove_scope(&mut self, slot: u8, slot_scope: SlotScopeRef) {
        let info = &mut self.slot_infos[slot as usize];
        let target = slot_scope.link.unwrap_or(usize::MAX);
        if let Some(i) = info.slot_scopes.iter().position(|s| *s == target) {
            info.slot_scopes.remove(i);
        }
    }
}
