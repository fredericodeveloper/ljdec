//! The condition builder, port of `conditionBuilder.h`.
//!
//! The C++ `ConditionBuilder` builds a `Node` graph of `Node*` pointers,
//! then links them into a list and rewrites the list into a boolean logic
//! tree, finally emitting a single [`Expression`]. In Rust, nodes live in
//! the `Ast` node arena (`nodes: Vec<Rc<RefCell<Node>>>`) and references
//! are `usize` indices.

use std::cell::RefCell;
use std::rc::Rc;

use crate::bytecode::BC_OP;
use crate::ast::types::{
    BinaryOp, ExpressionData, ExpressionType, UnaryOp, INVALID_ID,
};
use crate::ast::Ast;

/// Port of `ConditionBuilder::TYPE`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BuilderType {
    Assignment,
    Statement,
}

/// Port of `ConditionBuilder::Node::TYPE`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum NodeType {
    LessThan,
    LessEqual,
    GreaterThan,
    GreaterEqual,
    NotLessThan,
    NotLessEqual,
    NotGreaterThan,
    NotGreaterEqual,
    Equal,
    NotEqual,
    TruthyTest,
    FalsyTest,
    BoolTruthyTest,
    BoolFalsyTest,
    UnconditionalTrue,
    UnconditionalFalse,
    And,
    Or,
    NotAnd,
    NotOr,
    EndTarget,
    TrueTarget,
    FalseTarget,
}

/// Port of `Node::TYPE_PREFERENCE` (2D: [type][inverted]).
const TYPE_PREFERENCE: [[u8; 2]; NodeType::FalseTarget as usize + 1] = [
    [3, 3], // LessThan
    [3, 3], // LessEqual
    [3, 3], // GreaterThan
    [3, 3], // GreaterEqual
    [1, 1], // NotLessThan
    [1, 1], // NotLessEqual
    [1, 1], // NotGreaterThan
    [1, 1], // NotGreaterEqual
    [3, 3], // Equal
    [3, 3], // NotEqual
    [3, 3], // TruthyTest
    [2, 2], // FalsyTest
    [0, 0], // BoolTruthyTest
    [0, 0], // BoolFalsyTest
    [3, 3], // UnconditionalTrue
    [3, 3], // UnconditionalFalse
    [3, 3], // And
    [3, 3], // Or
    [0, 0], // NotAnd
    [0, 0], // NotOr
    [0, 0], // EndTarget
    [0, 0], // TrueTarget
    [0, 0], // FalseTarget
];

/// Port of `ConditionBuilder::Node`.
#[derive(Debug)]
pub struct Node {
    pub ty: NodeType,
    pub node_label: u32,
    pub target_label: u32,
    pub target_node: Option<usize>,
    pub has_alternate_target: bool,
    pub incoming_nodes: u32,
    pub inverted: bool,
    /// Identifies where this node's `expressions` live (port of the C++
    /// `std::vector<Expression*>* expressions` — a *pointer to a vector*
    /// shared between the statement and this node).
    pub expressions_ref: ExpressionRef,
    pub left_node: Option<usize>,
    pub right_node: Option<usize>,
}

impl Node {
    pub fn new(ty: NodeType) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            ty,
            node_label: INVALID_ID,
            target_label: INVALID_ID,
            target_node: None,
            has_alternate_target: false,
            incoming_nodes: 0,
            inverted: false,
            expressions_ref: ExpressionRef::Local,
            left_node: None,
            right_node: None,
        }))
    }
}

/// Identifies where a node's `expressions` vector lives.
///
/// Port of the C++ `std::vector<Expression*>*` indirection: the builder
/// sometimes receives a pointer to a statement's `assignment.expressions`
/// vector and sometimes a pointer to a *local* one-element vector.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExpressionRef {
    /// The builder-local one-element vector (used by
    /// `eliminate_conditions` for its `new_slot` expression).
    Local,
    /// `(&statement, index)` where the index is into
    /// `statement.assignment.expressions`.
    Statement { statement: usize },
}

impl Default for ExpressionRef {
    fn default() -> Self {
        ExpressionRef::Local
    }
}

/// Port of `Ast::ConditionBuilder`.
pub struct ConditionBuilder {
    pub builder_type: BuilderType,
    pub nodes: Vec<Rc<RefCell<Node>>>,
    pub condition_nodes: Vec<Rc<RefCell<Node>>>,
    pub end_assignment: Option<usize>,
    pub end_target: Option<usize>,
    pub true_target: Option<usize>,
    pub false_target: Option<usize>,
    /// The builder-local expressions vector (port of the `expressions`
    /// local in `eliminate_conditions`).
    pub local_expressions: Vec<Option<usize>>,
}

impl ConditionBuilder {
    /// Port of the C++ constructor.
    pub fn new(
        builder_type: BuilderType,
        end_target_label: u32,
        true_target_label: u32,
        false_target_label: u32,
    ) -> Self {
        let mut builder = Self {
            builder_type,
            nodes: Vec::new(),
            condition_nodes: Vec::new(),
            end_assignment: None,
            end_target: None,
            true_target: None,
            false_target: None,
            local_expressions: vec![None],
        };

        if builder_type == BuilderType::Assignment {
            let node = Node::new(NodeType::EndTarget);
            let index = builder.nodes.len();
            builder.nodes.push(node.clone());
            builder.end_target = Some(index);
            builder.nodes[index].borrow_mut().node_label = end_target_label;
        }

        let node = Node::new(NodeType::TrueTarget);
        let index = builder.nodes.len();
        builder.nodes.push(node.clone());
        builder.true_target = Some(index);
        builder.nodes[index].borrow_mut().node_label = true_target_label;

        let node = Node::new(NodeType::FalseTarget);
        let index = builder.nodes.len();
        builder.nodes.push(node.clone());
        builder.false_target = Some(index);
        builder.nodes[index].borrow_mut().node_label = false_target_label;

        builder
    }

    pub fn new_node(&mut self, ty: NodeType) -> usize {
        let node = Node::new(ty);
        let index = self.nodes.len();
        self.nodes.push(node);
        index
    }

    /// Port of `get_node_type`.
    pub fn get_node_type(instruction: BC_OP, swapped: bool) -> NodeType {
        match instruction {
            BC_OP::IsLt => {
                if swapped {
                    NodeType::GreaterThan
                } else {
                    NodeType::LessThan
                }
            }
            BC_OP::IsGe => {
                if swapped {
                    NodeType::NotGreaterThan
                } else {
                    NodeType::NotLessThan
                }
            }
            BC_OP::IsLe => {
                if swapped {
                    NodeType::GreaterEqual
                } else {
                    NodeType::LessEqual
                }
            }
            BC_OP::IsGt => {
                if swapped {
                    NodeType::NotGreaterEqual
                } else {
                    NodeType::NotLessEqual
                }
            }
            BC_OP::IsEqV | BC_OP::IsEqS | BC_OP::IsEqN | BC_OP::IsEqP => NodeType::Equal,
            BC_OP::IsNeV | BC_OP::IsNeS | BC_OP::IsNeN | BC_OP::IsNeP => {
                NodeType::NotEqual
            }
            BC_OP::IsTc | BC_OP::IsT => NodeType::TruthyTest,
            BC_OP::IsFc | BC_OP::IsF => NodeType::FalsyTest,
            BC_OP::Jmp => NodeType::UnconditionalTrue,
            _ => {
                eprintln!("Assertion failed: invalid condition opcode");
                unreachable!()
            }
        }
    }

    /// Port of `add_node`.
    pub fn add_node(
        &mut self,
        ty: NodeType,
        node_label: u32,
        target_label: u32,
        expressions_ref: ExpressionRef,
        has_alternate_target: bool,
    ) {
        let node = Node::new(ty);
        let index = self.nodes.len();
        self.nodes.push(node.clone());
        self.condition_nodes.push(node.clone());
        let node = self.condition_nodes.last().unwrap();
        let node_label_copy = node_label;
        let target_label_copy = target_label;
        let expr_ref_copy = expressions_ref;
        let alt_target_copy = has_alternate_target;
        let mut n = node.borrow_mut();
        n.node_label = node_label_copy;
        n.target_label = target_label_copy;
        n.expressions_ref = expr_ref_copy;
        n.has_alternate_target = alt_target_copy;
        let _ = index;
    }

    /// Port of `link_nodes`.
    pub fn link_nodes(&mut self) -> bool {
        match self.builder_type {
            BuilderType::Assignment => {
                self.end_assignment = self.condition_nodes.last().map(|n| Self::find_node_index(&self.nodes, n));
                self.condition_nodes.push(self.nodes[self.false_target.unwrap()].clone());
                self.condition_nodes.push(self.nodes[self.true_target.unwrap()].clone());
                self.condition_nodes.push(self.nodes[self.end_target.unwrap()].clone());
            }
            BuilderType::Statement => {
                self.condition_nodes.push(self.nodes[self.true_target.unwrap()].clone());
                self.condition_nodes.push(self.nodes[self.false_target.unwrap()].clone());
            }
        }

        for i in 0..self.condition_nodes.len() {
            let target_label = self.condition_nodes[i].borrow().target_label;
            if target_label == INVALID_ID {
                continue;
            }

            let mut found = false;
            for j in 0..self.condition_nodes.len() {
                if self.condition_nodes[i].borrow().target_label
                    == self.condition_nodes[j].borrow().node_label
                {
                    self.condition_nodes[j].borrow_mut().incoming_nodes += 1;
                    // C++ stores the matched `Node*`; arena index equivalent.
                    let t = Self::find_node_index(&self.nodes, &self.condition_nodes[j]);
                    self.condition_nodes[i].borrow_mut().target_node = Some(t);
                    found = true;
                    break;
                }
            }

            if !found {
                return false;
            }
        }

        self.condition_nodes.pop();
        if self.builder_type == BuilderType::Assignment {
            self.condition_nodes.pop();
        }
        true
    }

    /// Port of `fix_return_nodes`.
    pub fn fix_return_nodes(&mut self) {
        for i in (0..self.condition_nodes.len().saturating_sub(1)).rev() {
            let target_node_type = self.condition_nodes[i]
                .borrow()
                .target_node
                .map(|t| self.nodes[t].borrow().ty)
                .unwrap_or(NodeType::FalseTarget);

            match target_node_type {
                NodeType::EndTarget => {
                    let is_truthy = self.condition_nodes[i].borrow().ty
                        == NodeType::TruthyTest;
                    let target = if is_truthy {
                        self.true_target.clone().unwrap()
                    } else {
                        self.false_target.clone().unwrap()
                    };
                    let target_type = self.condition_nodes[i].borrow().ty;
                    self.condition_nodes[i].borrow_mut().target_node = Some(target);
                    // incomingNodes++ on the new target
                    {
                        let new_target = self.condition_nodes[i]
                            .borrow()
                            .target_node
                            .expect("target node");
                        self.nodes[new_target].borrow_mut().incoming_nodes += 1;
                    }
                    self.condition_nodes[i].borrow_mut().inverted =
                        target_type == NodeType::FalsyTest;
                    continue;
                }
                NodeType::FalseTarget => {
                    self.condition_nodes[i].borrow_mut().inverted = true;
                    // fall-through to TRUE_TARGET
                }
                NodeType::TrueTarget => {
                    if self.builder_type == BuilderType::Statement {
                        continue;
                    }
                    match self.condition_nodes[i].borrow().ty {
                        NodeType::TruthyTest => {
                            self.condition_nodes[i].borrow_mut().ty =
                                NodeType::BoolTruthyTest;
                            continue;
                        }
                        NodeType::FalsyTest => {
                            self.condition_nodes[i].borrow_mut().ty =
                                NodeType::BoolFalsyTest;
                            continue;
                        }
                        _ => {}
                    }
                    continue;
                }
                _ => {
                    let ty = self.condition_nodes[i].borrow().ty;
                    let inverted = self.condition_nodes[i].borrow().inverted as usize;
                    if TYPE_PREFERENCE[ty as usize][inverted] != 3 {
                        self.condition_nodes[i].borrow_mut().inverted = true;
                    }
                    continue;
                }
            }
        }

        if self.builder_type != BuilderType::Statement
            || self.condition_nodes
                [self.condition_nodes.len() - 2]
                .borrow()
                .inverted
        {
            return;
        }
        let last = self.condition_nodes.len() - 2;
        let node_rc = self.condition_nodes[last].clone();
        let copy = self.copy_node(&node_rc);
        let right = self.new_node(NodeType::UnconditionalFalse);
        self.nodes[right].borrow_mut().inverted = true;
        {
            let target = self.condition_nodes[last].borrow().target_node;
            if let Some(target) = target {
                {
                    let mut tn = self.nodes[target].borrow_mut();
                    tn.incoming_nodes = tn.incoming_nodes.wrapping_sub(1);
                }
            }
        }
        let node = &mut self.condition_nodes[last].borrow_mut();
        node.left_node = Some(copy);
        node.right_node = Some(right);
        node.target_node = Some(self.false_target.expect("false target"));
        self.nodes
            [self.false_target.expect("false target")]
            .borrow_mut()
            .incoming_nodes += 1;
        node.ty = NodeType::NotOr;
        node.inverted = true;
    }

    /// Port of `build_boolean_logic`.
    pub fn build_boolean_logic(&mut self) -> bool {
        let mut i = self.condition_nodes.len().saturating_sub(1);
        while i > 1 {
            i = i.saturating_sub(1);
            if self.condition_nodes[i].borrow().incoming_nodes == 0 {
                let prev_target = self.condition_nodes[i - 1].borrow().target_node;
                let cur_target = self.condition_nodes[i].borrow().target_node;
                // C++ compares pointers: `cn[i-1]->targetNode == cn[i+1]` and
                // `cn[i]->targetNode == cn[i+1]` — target vs. node identity,
                // not target vs. target.
                let next_nodes_idx = self.nodes_idx_of(i + 1);

                if prev_target == cur_target {
                    if self.condition_nodes[i - 1].borrow().inverted
                        != self.condition_nodes[i].borrow().inverted
                    {
                        if !Self::invert_any_node(
                            &mut self.nodes,
                            &self.condition_nodes[i - 1],
                            &self.condition_nodes[i],
                        ) {
                            return false;
                        }
                    }
                    self.merge_nodes(i - 1, i);
                    let inverted = self.condition_nodes[i - 1].borrow().inverted;
                    self.condition_nodes[i - 1].borrow_mut().ty = if inverted {
                        NodeType::NotAnd
                    } else {
                        NodeType::Or
                    };
                    self.condition_nodes.remove(i);
                    i = self.condition_nodes.len().saturating_sub(1);
                } else if prev_target == Some(next_nodes_idx) {
                    if self.condition_nodes[i - 1].borrow().inverted
                        == self.condition_nodes[i].borrow().inverted
                    {
                        if !Self::invert_any_node(
                            &mut self.nodes,
                            &self.condition_nodes[i - 1],
                            &self.condition_nodes[i],
                        ) {
                            return false;
                        }
                    }
                    self.merge_nodes(i - 1, i);
                    let inverted = self.condition_nodes[i - 1].borrow().inverted;
                    self.condition_nodes[i - 1].borrow_mut().ty = if inverted {
                        NodeType::NotOr
                    } else {
                        NodeType::And
                    };
                    self.condition_nodes.remove(i);
                    i = self.condition_nodes.len().saturating_sub(1);
                } else if cur_target == Some(next_nodes_idx) {
                    if self.condition_nodes[i - 1].borrow().inverted
                        == self.condition_nodes[i].borrow().inverted
                    {
                        Self::invert_node(&mut self.nodes, &self.condition_nodes[i]);
                    }
                    let node_rc = self.condition_nodes[i].clone();
                    let copy = self.copy_node(&node_rc);
                    let right = self.new_node(NodeType::UnconditionalFalse);
                    let new_inverted = !self.condition_nodes[i].borrow().inverted;
                    self.nodes[right].borrow_mut().inverted = new_inverted;

                    let prev_target = self.condition_nodes[i].borrow().target_node;
                    let cur_target = self.condition_nodes[i - 1].borrow().target_node;
                    self.condition_nodes[i].borrow_mut().target_node = cur_target;
                    self.condition_nodes[i - 1].borrow_mut().target_node = prev_target;

                    let has_alternate = self.condition_nodes[i - 1]
                        .borrow()
                        .has_alternate_target;
                    {
                        let node = &mut self.condition_nodes[i].borrow_mut();
                        node.left_node = Some(copy);
                        node.right_node = Some(right);
                        node.inverted = new_inverted;
                        node.ty = if new_inverted {
                            NodeType::NotOr
                        } else {
                            NodeType::And
                        };
                        node.has_alternate_target = has_alternate;
                    }
                    self.merge_nodes(i - 1, i);
                    let inverted = self.condition_nodes[i - 1].borrow().inverted;
                    self.condition_nodes[i - 1].borrow_mut().ty = if inverted {
                        NodeType::NotAnd
                    } else {
                        NodeType::Or
                    };
                    self.condition_nodes.remove(i);
                    i = self.condition_nodes.len().saturating_sub(1);
                } else if self.condition_nodes[i].borrow().has_alternate_target
                    && (prev_target == self.end_assignment
                        || self.end_assignment
                            .map(|e| Rc::ptr_eq(&self.condition_nodes[i + 1], &self.nodes[e]))
                            .unwrap_or(false))
                {
                    {
                        let target = self.condition_nodes[i].borrow().target_node;
                        if let Some(target) = target {
                            {
                    let mut tn = self.nodes[target].borrow_mut();
                    tn.incoming_nodes = tn.incoming_nodes.wrapping_sub(1);
                }
                        }
                    }
                    self.condition_nodes[i]
                        .borrow_mut()
                        .target_node = self.end_assignment;
                    if let Some(end) = self.end_assignment {
                        self.nodes[end].borrow_mut().incoming_nodes += 1;
                    }
                    i += 1;
                } else if cur_target == self.end_assignment
                    && self.condition_nodes[i - 1].borrow().has_alternate_target
                {
                    {
                        let target = self.condition_nodes[i - 1].borrow().target_node;
                        if let Some(target) = target {
                            {
                    let mut tn = self.nodes[target].borrow_mut();
                    tn.incoming_nodes = tn.incoming_nodes.wrapping_sub(1);
                }
                        }
                    }
                    self.condition_nodes[i - 1]
                        .borrow_mut()
                        .target_node = self.end_assignment;
                    if let Some(end) = self.end_assignment {
                        self.nodes[end].borrow_mut().incoming_nodes += 1;
                    }
                    i += 1;
                }
            } else if self.condition_nodes[i].borrow().incoming_nodes == 1
                && self.condition_nodes[i - 1].borrow().target_node
                    == Some(self.nodes_idx_of(i))
            {
                let node_rc = self.condition_nodes[i - 1].clone();
                let copy = self.copy_node(&node_rc);
                let right = self.new_node(NodeType::UnconditionalFalse);
                let new_inverted = !self.condition_nodes[i - 1].borrow().inverted;
                self.nodes[right].borrow_mut().inverted = new_inverted;
                let has_alternate = self.condition_nodes[i].borrow().has_alternate_target;
                {
                    let node = &mut self.condition_nodes[i - 1].borrow_mut();
                    node.left_node = Some(copy);
                    node.right_node = Some(right);
                    node.inverted = new_inverted;
                    node.ty = if new_inverted {
                        NodeType::NotOr
                    } else {
                        NodeType::And
                    };
                    node.has_alternate_target = has_alternate;
                }

                let equal =
                    self.condition_nodes[i - 1].borrow().inverted
                        == self.condition_nodes[i].borrow().inverted;
                self.merge_nodes(i - 1, i);
                let inverted = self.condition_nodes[i - 1].borrow().inverted;
                self.condition_nodes[i - 1].borrow_mut().ty = if equal {
                    if inverted {
                        NodeType::NotAnd
                    } else {
                        NodeType::Or
                    }
                } else if inverted {
                    NodeType::NotOr
                } else {
                    NodeType::And
                };
                self.condition_nodes.remove(i);
                i = self.condition_nodes.len().saturating_sub(1);
            }
        }

        self.condition_nodes.pop();
        self.condition_nodes.len() == 1
    }

    /// Port of `invert_any_node`.
    fn invert_any_node(
        nodes: &mut Vec<Rc<RefCell<Node>>>,
        left_node: &Rc<RefCell<Node>>,
        right_node: &Rc<RefCell<Node>>,
    ) -> bool {
        let left_target_type = nodes
            [left_node.borrow().target_node.expect("target")]
            .borrow()
            .ty;
        let right_target_type = nodes
            [right_node.borrow().target_node.expect("target")]
            .borrow()
            .ty;

        fn score(nodes: &[Rc<RefCell<Node>>], node: &Rc<RefCell<Node>>) -> i32 {
            let node = node.borrow();
            match node.ty {
                NodeType::And | NodeType::Or | NodeType::NotAnd | NodeType::NotOr => {
                    let l = score(nodes, &nodes[node.left_node.expect("left")]);
                    let r = score(nodes, &nodes[node.right_node.expect("right")]);
                    l + r
                }
                _ => {
                    let inverted = node.inverted as usize;
                    TYPE_PREFERENCE[node.ty as usize][1 - inverted] as i32
                        - TYPE_PREFERENCE[node.ty as usize][inverted] as i32
                }
            }
        }

        if left_target_type < NodeType::EndTarget {
            if right_target_type < NodeType::EndTarget {
                let left_score = score(nodes, left_node);
                let right_score = score(nodes, right_node);
                let target = if left_score > 0 {
                    if left_score >= right_score {
                        left_node.clone()
                    } else {
                        right_node.clone()
                    }
                } else {
                    if left_score > right_score {
                        left_node.clone()
                    } else {
                        right_node.clone()
                    }
                };
                Self::invert_node(nodes, &target);
            } else {
                Self::invert_node(nodes, left_node);
            }
        } else {
            if right_target_type > NodeType::EndTarget {
                return false;
            }
            Self::invert_node(nodes, right_node);
        }

        true
    }

    /// Port of `invert_node`.
    fn invert_node(nodes: &mut Vec<Rc<RefCell<Node>>>, node: &Rc<RefCell<Node>>) {
        let index = Self::find_node_index(nodes, node);
        let (inverted, ty, left, right) = {
            let n = &nodes[index];
            let n = n.borrow();
            (!n.inverted, n.ty, n.left_node, n.right_node)
        };
        nodes[index].borrow_mut().inverted = inverted;
        let inverted_usize = inverted as usize;
        if TYPE_PREFERENCE[ty as usize][inverted_usize] != 0 {
            return;
        }
        if let Some(left) = left {
            let left_rc = nodes[left].clone();
            Self::invert_node(nodes, &left_rc);
        }
        if let Some(right) = right {
            let right_rc = nodes[right].clone();
            Self::invert_node(nodes, &right_rc);
        }
        // The C++ expression:
        //   node->type = node->inverted
        //       ? (node->type == AND ? NOT_OR : NOT_AND)
        //       : (node->type == NOT_AND ? OR : AND)
        let final_ty = if inverted {
            if ty == NodeType::And {
                NodeType::NotOr
            } else {
                NodeType::NotAnd
            }
        } else {
            if ty == NodeType::NotAnd {
                NodeType::Or
            } else {
                NodeType::And
            }
        };
        nodes[index].borrow_mut().ty = final_ty;
    }

    fn find_node_index(nodes: &Vec<Rc<RefCell<Node>>>, node: &Rc<RefCell<Node>>) -> usize {
        nodes.iter().position(|n| Rc::ptr_eq(n, node)).expect("node")
    }

    /// Converts an index into `condition_nodes` to an index into the `nodes`
    /// arena. All cross-node references (`target_node`, `left_node`,
    /// `right_node`) are stored as arena indices, mirroring C++ pointer
    /// identity (the C++ code compares `Node*` pointers throughout).
    fn nodes_idx_of(&self, cn_idx: usize) -> usize {
        Self::find_node_index(&self.nodes, &self.condition_nodes[cn_idx])
    }

    /// Port of `copy_node`.
    pub fn copy_node(&mut self, node: &Rc<RefCell<Node>>) -> usize {
        let copy = Node::new(node.borrow().ty);
        let index = self.nodes.len();
        self.nodes.push(copy.clone());
        {
            let n = &mut self.nodes[index].borrow_mut();
            n.inverted = node.borrow().inverted;
            n.expressions_ref = node.borrow().expressions_ref;
            n.left_node = node.borrow().left_node;
            n.right_node = node.borrow().right_node;
        }
        index
    }

    /// Port of `merge_nodes`.
    pub fn merge_nodes(&mut self, node_index: usize, target_node_index: usize) {
        let node_rc = self.condition_nodes[node_index].clone();
        let target_rc = self.condition_nodes[target_node_index].clone();

        let copy = self.copy_node(&node_rc);
        // C++ stores the `Node*` of the merge target in `rightNode`.
        let target_nodes_idx = Self::find_node_index(&self.nodes, &target_rc);
        let (target_target, target_has_alternate, target_inverted) = {
            let n = target_rc.borrow();
            (n.target_node, n.has_alternate_target, n.inverted)
        };
        // C++ decrements the incoming count of the merged node's *current*
        // target (`node->targetNode->incomingNodes--`).
        let old_target = node_rc.borrow().target_node;

        {
            let node = &mut node_rc.borrow_mut();
            node.left_node = Some(copy);
            node.right_node = Some(target_nodes_idx);
            node.target_node = target_target;
            if !target_has_alternate {
                node.has_alternate_target = false;
            }
            node.inverted = target_inverted;
        }

        if let Some(ot) = old_target {
            {
                let mut tn = self.nodes[ot].borrow_mut();
                tn.incoming_nodes = tn.incoming_nodes.wrapping_sub(1);
            }
        }
    }

    /// Port of `build_expression`.
    pub fn build_expression(&mut self, ast: &mut Ast, node_index: usize) -> Option<usize> {
        let node = &self.nodes[node_index];
        let ty = node.borrow().ty;
        let inverted = node.borrow().inverted;
        let expressions = self.get_expressions(ast, &node.borrow().expressions_ref);

        match ty {
            NodeType::LessThan
            | NodeType::LessEqual
            | NodeType::GreaterThan
            | NodeType::GreaterEqual => {
                let expr = Self::build_binary(ast, ty, expressions[0], expressions[1]);
                Some(if inverted {
                    Self::build_not(ast, expr)
                } else {
                    expr
                })
            }
            NodeType::NotLessThan
            | NodeType::NotLessEqual
            | NodeType::NotGreaterThan
            | NodeType::NotGreaterEqual => {
                let expr = Self::build_binary(ast, ty, expressions[0], expressions[1]);
                Some(if inverted {
                    expr
                } else {
                    Self::build_not(ast, expr)
                })
            }
            NodeType::Equal => Some(Self::build_binary(
                ast,
                if inverted {
                    NodeType::NotEqual
                } else {
                    NodeType::Equal
                },
                expressions[0],
                expressions[1],
            )),
            NodeType::NotEqual => Some(Self::build_binary(
                ast,
                if inverted {
                    NodeType::Equal
                } else {
                    NodeType::NotEqual
                },
                expressions[0],
                expressions[1],
            )),
            NodeType::TruthyTest => Some(if inverted {
                Self::build_not(ast, *expressions.last().unwrap())
            } else {
                *expressions.last().unwrap()
            }),
            NodeType::FalsyTest => Some(if inverted {
                *expressions.last().unwrap()
            } else {
                Self::build_not(ast, *expressions.last().unwrap())
            }),
            NodeType::BoolTruthyTest => {
                let last = *expressions.last().unwrap();
                Some(if inverted {
                    Self::build_not(ast, last)
                } else {
                    let inner = Self::build_not(ast, last);
                    Self::build_not(ast, inner)
                })
            }
            NodeType::BoolFalsyTest => {
                let last = *expressions.last().unwrap();
                Some(if inverted {
                    let inner = Self::build_not(ast, last);
                    Self::build_not(ast, inner)
                } else {
                    Self::build_not(ast, last)
                })
            }
            NodeType::UnconditionalTrue => {
                Some(ast.new_primitive(if inverted { 1 } else { 2 }))
            }
            NodeType::UnconditionalFalse => {
                Some(ast.new_primitive(if inverted { 2 } else { 1 }))
            }
            NodeType::And
            | NodeType::Or
            | NodeType::NotAnd
            | NodeType::NotOr => {
                let (left_idx, right_idx) = {
                    let n = node.borrow();
                    (n.left_node, n.right_node)
                };
                let left = self.build_expression(ast, left_idx.unwrap())?;
                let right = self.build_expression(ast, right_idx.unwrap())?;
                let expr = Self::build_binary(ast, ty, left, right);
                if ty == NodeType::NotAnd || ty == NodeType::NotOr {
                    Some(if inverted {
                        expr
                    } else {
                        Self::build_not(ast, expr)
                    })
                } else {
                    Some(if inverted {
                        Self::build_not(ast, expr)
                    } else {
                        expr
                    })
                }
            }
            _ => {
                eprintln!("Assertion failed: invalid node type");
                None
            }
        }
    }

    fn build_not(ast: &mut Ast, operand: usize) -> usize {
        let expr = ast.new_expression(ExpressionType::UnaryOperation);
        let e = &mut ast.expressions[expr].borrow_mut();
        match &mut e.data {
            ExpressionData::UnaryOperation(op) => {
                op.ty = UnaryOp::Not;
                op.operand = Some(operand);
            }
            _ => unreachable!(),
        }
        expr
    }

    fn build_binary(ast: &mut Ast, ty: NodeType, left: usize, right: usize) -> usize {
        let expr = ast.new_expression(ExpressionType::BinaryOperation);
        let binary_op = match ty {
            NodeType::LessThan | NodeType::NotLessThan => BinaryOp::LessThan,
            NodeType::LessEqual | NodeType::NotLessEqual => BinaryOp::LessEqual,
            NodeType::GreaterThan | NodeType::NotGreaterThan => BinaryOp::GreaterThan,
            NodeType::GreaterEqual | NodeType::NotGreaterEqual => {
                BinaryOp::GreaterEqual
            }
            NodeType::Equal => BinaryOp::Equal,
            NodeType::NotEqual => BinaryOp::NotEqual,
            NodeType::And | NodeType::NotAnd => BinaryOp::And,
            NodeType::Or | NodeType::NotOr => BinaryOp::Or,
            _ => {
                eprintln!("Assertion failed: invalid binary node type");
                unreachable!()
            }
        };
        let e = &mut ast.expressions[expr].borrow_mut();
        match &mut e.data {
            ExpressionData::BinaryOperation(op) => {
                op.ty = binary_op;
                op.left_operand = Some(left);
                op.right_operand = Some(right);
            }
            _ => unreachable!(),
        }
        expr
    }

    /// Port of `build_condition`.
    ///
    /// The C++ `build_condition` calls `build_expression` on the *last*
    /// element of `condition_nodes` (which is a single root node at this
    /// point — `build_boolean_logic` pops down to one).
    pub fn build_condition(&mut self, ast: &mut Ast) -> Option<usize> {
        if self.link_nodes() {
            self.fix_return_nodes();
            if self.build_boolean_logic() {
                let root = self.condition_nodes.last().unwrap();
                let root_index = Self::find_node_index(&self.nodes, root);
                return self.build_expression(ast, root_index);
            }
        }
        None
    }

    /// Resolves an [`ExpressionRef`] to the actual expression indices.
    pub fn get_expressions(&self, ast: &Ast, ref_: &ExpressionRef) -> Vec<usize> {
        match ref_ {
            ExpressionRef::Statement { statement } => {
                let stmt = &ast.statements[*statement].borrow();
                stmt.assignment
                    .expressions
                    .iter()
                    .filter_map(|e| *e)
                    .collect()
            }
            ExpressionRef::Local => {
                self.local_expressions.iter().filter_map(|e| *e).collect()
            }
        }
    }
}
