//! Faithful port of `Ast::eliminate_slots` and its helpers (ast.cpp
//! 1427-2041).
//!
//! The C++ original tracks open slot positions as `Expression**` member
//! handles; here they are expression arena indices, and `replace_member_expr`
//! performs the member replacement by locating the expression inside the
//! owning statement (each open slot expression is unique within its
//! statement). Scope references mirror C++'s `SlotScope**` indirection:
//! variables hold copies, and live reads/writes go through the collector's
//! storage slots (`resolve` / `sc_redirect`).

use std::cell::RefCell;
use std::rc::Rc;

use crate::ast::condition::{BuilderType, ConditionBuilder, ExpressionRef, NodeType};
use crate::ast::types::{
    BlockInfo, ConstantKind, ConstantType, ExpressionData, Function, SlotScopeRef,
    StatementType, VariableType, INVALID_ID,
};
use crate::ast::Ast;
use crate::bytecode::BC_OP;

impl Ast {
    // ------------------------------------------------------------------
    // Helpers
    // ------------------------------------------------------------------

    /// C++: `(*var->slotScope)->usages` (live scope object read).
    pub(crate) fn sc_usages(
        &self,
        function: &Rc<RefCell<Function>>,
        slot_scope: &Option<SlotScopeRef>,
    ) -> u32 {
        match slot_scope {
            Some(r) => {
                let f = function.borrow();
                let resolved = f.slot_scope_collector.resolve(r);
                f.slot_scope_collector
                    .scopes
                    .get(resolved.scope)
                    .map(|s| s.borrow().usages)
                    .unwrap_or(0)
            }
            None => 0,
        }
    }

    /// C++: the live scope reference behind `var->slotScope`.
    pub(crate) fn sc_live(
        &self,
        function: &Rc<RefCell<Function>>,
        slot_scope: &Option<SlotScopeRef>,
    ) -> Option<SlotScopeRef> {
        match slot_scope {
            Some(r) => {
                let f = function.borrow();
                Some(f.slot_scope_collector.resolve(r))
            }
            None => None,
        }
    }

    /// C++: `*a->slotScope == *b->slotScope` (live scope object comparison).
    pub(crate) fn sc_same(
        &self,
        function: &Rc<RefCell<Function>>,
        a: &Option<SlotScopeRef>,
        b: &Option<SlotScopeRef>,
    ) -> bool {
        match (a, b) {
            (Some(x), Some(y)) => {
                let lx = self.sc_live(function, &Some(*x));
                let ly = self.sc_live(function, &Some(*y));
                match (lx, ly) {
                    (Some(x), Some(y)) => x == y,
                    _ => false,
                }
            }
            (None, None) => true,
            _ => false,
        }
    }

    /// C++: `*targetVar->slotScope = *otherVar->slotScope` — redirect the
    /// storage the target reference points at to `value` (already the live
    /// reference of the source scope).
    pub(crate) fn sc_redirect(
        &mut self,
        function: &Rc<RefCell<Function>>,
        target: &SlotScopeRef,
        value: SlotScopeRef,
    ) {
        if let Some(l) = target.link {
            let mut f = function.borrow_mut();
            if l < f.slot_scope_collector.slot_scopes.len() {
                f.slot_scope_collector.slot_scopes[l] = value;
            }
        }
    }

    /// Port of the `has_self_reference` lambda (ast.cpp:1428-1470).
    pub(crate) fn has_self_reference(&self, target_slot: u8, expr: usize) -> bool {
        let e = self.expressions[expr].borrow();
        match &e.data {
            ExpressionData::Function(f) => {
                if let Some(fi) = f {
                    let fu = self.functions[*fi].borrow();
                    fu.upvalues
                        .iter()
                        .any(|u| u.is_local && u.slot == target_slot)
                } else {
                    false
                }
            }
            ExpressionData::Variable(v) => match v.ty {
                VariableType::Slot => v.slot == target_slot,
                VariableType::TableIndex => {
                    let t = v
                        .table
                        .map(|t| self.has_self_reference(target_slot, t))
                        .unwrap_or(false);
                    let ti = v
                        .table_index
                        .map(|t| self.has_self_reference(target_slot, t))
                        .unwrap_or(false);
                    t || ti
                }
                // C++ falls through to `return false` for upvalue/global.
                _ => false,
            },
            ExpressionData::FunctionCall(fc) => {
                fc.function
                    .map(|f| self.has_self_reference(target_slot, f))
                    .unwrap_or(false)
                    || fc
                        .arguments
                        .iter()
                        .filter_map(|a| *a)
                        .any(|a| self.has_self_reference(target_slot, a))
                    || fc
                        .multres_argument
                        .map(|m| self.has_self_reference(target_slot, m))
                        .unwrap_or(false)
            }
            ExpressionData::Table(t) => {
                t.fields.iter().any(|f| {
                    f.key
                        .map(|k| self.has_self_reference(target_slot, k))
                        .unwrap_or(false)
                        || f.value
                            .map(|v| self.has_self_reference(target_slot, v))
                            .unwrap_or(false)
                }) || t
                    .multres_field
                    .map(|m| self.has_self_reference(target_slot, m))
                    .unwrap_or(false)
            }
            ExpressionData::BinaryOperation(b) => {
                b.left_operand
                    .map(|l| self.has_self_reference(target_slot, l))
                    .unwrap_or(false)
                    || b.right_operand
                        .map(|r| self.has_self_reference(target_slot, r))
                        .unwrap_or(false)
            }
            ExpressionData::UnaryOperation(u) => u
                .operand
                .map(|o| self.has_self_reference(target_slot, o))
                .unwrap_or(false),
            _ => false,
        }
    }

    /// Replace the member holding expression `old` inside statement
    /// `stmt_idx` with `new`. Port of C++ `*openSlots[j] = expr`.
    pub(crate) fn replace_member_expr(
        &mut self,
        stmt_idx: usize,
        old: usize,
        new_expr: usize,
    ) -> bool {
        // 1. Flat members of the statement.
        {
            let s = self.statements[stmt_idx].clone();
            let mut sm = s.borrow_mut();
            for e in sm.assignment.expressions.iter_mut() {
                if *e == Some(old) {
                    *e = Some(new_expr);
                    return true;
                }
            }
            if sm.assignment.multres_return == Some(old) {
                sm.assignment.multres_return = Some(new_expr);
                return true;
            }
            for v in sm.assignment.variables.iter_mut() {
                if v.table == Some(old) {
                    v.table = Some(new_expr);
                    return true;
                }
                if v.table_index == Some(old) {
                    v.table_index = Some(new_expr);
                    return true;
                }
            }
        }
        // 2. Collect expression roots, then walk the trees.
        let roots: Vec<usize> = {
            let s = self.statements[stmt_idx].clone();
            let sm = s.borrow();
            let mut r: Vec<usize> =
                sm.assignment.expressions.iter().filter_map(|e| *e).collect();
            if let Some(m) = sm.assignment.multres_return {
                r.push(m);
            }
            for v in sm.assignment.variables.iter() {
                if let Some(t) = v.table {
                    r.push(t);
                }
                if let Some(ti) = v.table_index {
                    r.push(ti);
                }
            }
            r
        };
        for root in roots {
            if self.replace_in_tree(root, old, new_expr, 0) {
                return true;
            }
        }
        false
    }

    fn replace_in_tree(
        &mut self,
        expr: usize,
        old: usize,
        new_expr: usize,
        depth: u32,
    ) -> bool {
        if depth > 64 {
            return false;
        }
        // Direct member replacement (mirrors the C++ register_slots sites:
        // call function/arguments/multres, binary operands, unary operand,
        // variable table/tableIndex).
        {
            let e = self.expressions[expr].clone();
            let mut em = e.borrow_mut();
            let hit = match &mut em.data {
                ExpressionData::FunctionCall(fc) => {
                    if fc.function == Some(old) {
                        fc.function = Some(new_expr);
                        true
                    } else if let Some(a) =
                        fc.arguments.iter_mut().find(|a| **a == Some(old))
                    {
                        *a = Some(new_expr);
                        true
                    } else if fc.multres_argument == Some(old) {
                        fc.multres_argument = Some(new_expr);
                        true
                    } else {
                        false
                    }
                }
                ExpressionData::BinaryOperation(b) => {
                    if b.left_operand == Some(old) {
                        b.left_operand = Some(new_expr);
                        true
                    } else if b.right_operand == Some(old) {
                        b.right_operand = Some(new_expr);
                        true
                    } else {
                        false
                    }
                }
                ExpressionData::UnaryOperation(u) => {
                    if u.operand == Some(old) {
                        u.operand = Some(new_expr);
                        true
                    } else {
                        false
                    }
                }
                ExpressionData::Variable(v) => {
                    if v.table == Some(old) {
                        v.table = Some(new_expr);
                        true
                    } else if v.table_index == Some(old) {
                        v.table_index = Some(new_expr);
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if hit {
                return true;
            }
        }
        // Recurse into children.
        let children: Vec<usize> = {
            let e = self.expressions[expr].clone();
            let em = e.borrow();
            match &em.data {
                ExpressionData::FunctionCall(fc) => {
                    let mut c: Vec<usize> =
                        fc.arguments.iter().filter_map(|a| *a).collect();
                    if let Some(f) = fc.function {
                        c.push(f);
                    }
                    if let Some(m) = fc.multres_argument {
                        c.push(m);
                    }
                    c
                }
                ExpressionData::BinaryOperation(b) => {
                    let mut c = Vec::new();
                    if let Some(l) = b.left_operand {
                        c.push(l);
                    }
                    if let Some(r) = b.right_operand {
                        c.push(r);
                    }
                    c
                }
                ExpressionData::UnaryOperation(u) => {
                    u.operand.into_iter().collect()
                }
                ExpressionData::Variable(v) => {
                    let mut c = Vec::new();
                    if let Some(t) = v.table {
                        c.push(t);
                    }
                    if let Some(ti) = v.table_index {
                        c.push(ti);
                    }
                    c
                }
                _ => Vec::new(),
            }
        };
        for c in children {
            if self.replace_in_tree(c, old, new_expr, depth + 1) {
                return true;
            }
        }
        false
    }

    /// C++ `assert` inside non-Result passes: panic with the C++ message so
    /// failures are loud (the C++ original throws `Error` instead).
    pub(crate) fn elim_assert(&self, cond: bool, msg: &str) {
        if !cond {
            panic!("Assert: {msg}");
        }
    }

    /// Variable slot of an expression, or `u8::MAX` when it is not a slot
    /// variable (used for slot comparisons; C++ would read `.slot` blindly).
    fn expr_slot(&self, expr: usize) -> u8 {
        match &self.expressions[expr].borrow().data {
            ExpressionData::Variable(v) => v.slot,
            _ => u8::MAX,
        }
    }
}

impl Ast {
    /// Port of `Ast::eliminate_slots` (ast.cpp:1427-2041).
    pub(crate) fn eliminate_slots(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &mut Vec<Option<usize>>,
        previous_block: Option<&BlockInfo>,
    ) {
        let mut i = 0usize;
        while i < block.len() {
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            let stmt_ty = stmt.borrow().ty;

            // ---- first switch (C++ 1476-1595) ----
            match stmt_ty {
                StatementType::Condition => {
                    // Slot swap (C++ 1477-1490).
                    if stmt.borrow().condition.allow_slot_swap
                        && i > 0
                        && !function
                            .borrow()
                            .is_valid_label(stmt.borrow().instruction.label)
                    {
                        let prev_idx = block[i - 1].unwrap();
                        let prev = Rc::clone(&self.statements[prev_idx]);
                        if prev.borrow().ty == StatementType::Assignment {
                            let pv = prev.borrow().assignment.variables.clone();
                            if pv.len() == 1 && pv[0].ty == VariableType::Slot {
                                let prev_usages =
                                    self.sc_usages(&function, &pv[0].slot_scope);
                                let exprs =
                                    stmt.borrow().assignment.expressions.clone();
                                let e0_slot = exprs
                                    .first()
                                    .and_then(|e| *e)
                                    .map(|e| self.expr_slot(e))
                                    .unwrap_or(u8::MAX);
                                if prev_usages == 1 && pv[0].slot == e0_slot {
                                    let e0 = exprs[0];
                                    let e1 = exprs.get(1).and_then(|e| *e);
                                    let mut s = stmt.borrow_mut();
                                    s.assignment.expressions[0] = e1;
                                    if s.assignment.expressions.len() > 1 {
                                        s.assignment.expressions[1] = e0;
                                    }
                                    // C++ openSlots cells are addresses of the
                                    // expressions vector slots (&expressions[0],
                                    // &expressions[1]); swapping the vector
                                    // contents swaps what the cells reference,
                                    // so the fold loop afterwards sees the
                                    // swapped operands. Emulate that by
                                    // swapping the open-slot entries too.
                                    if s.assignment.open_slots.len() == 2 {
                                        s.assignment.open_slots.swap(0, 1);
                                    }
                                    s.condition.swapped = true;
                                }
                            }
                        }
                    }
                }
                StatementType::GenericFor | StatementType::Declaration => {
                    // Pull-in loop (C++ 1492-1535).
                    while i > 0
                        && !function
                            .borrow()
                            .is_valid_label(stmt.borrow().instruction.label)
                    {
                        let prev_idx = block[i - 1].unwrap();
                        let prev = Rc::clone(&self.statements[prev_idx]);
                        let prev_ty = prev.borrow().ty;
                        let mut pull_in = false;

                        if prev_ty == StatementType::Assignment {
                            let pv = prev.borrow().assignment.variables.clone();
                            // C++ compares against
                            // expressions[openSlots.size() - 1]->variable->slot
                            let last_open_slot = {
                                let exprs =
                                    stmt.borrow().assignment.expressions.clone();
                                let os_len =
                                    stmt.borrow().assignment.open_slots.len();
                                exprs
                                    .get(os_len.wrapping_sub(1))
                                    .and_then(|e| *e)
                                    .map(|e| self.expr_slot(e))
                            };
                            let first_slot = pv.first().map(|v| v.slot);
                            if let (Some(fs), Some(lo)) = (first_slot, last_open_slot) {
                                if fs <= lo {
                                    // `break` out of the inner switch in C++:
                                    // fall through to the multres check below.
                                } else {
                                    self.elim_assert(
                                        pv.len() == 1
                                            && self.sc_usages(
                                                &function,
                                                &pv[0].slot_scope,
                                            ) == 0,
                                        "Invalid expression list assignment",
                                    );
                                    pull_in = true;
                                }
                            } else {
                                // C++ would dereference blindly; treat as no-match.
                                pull_in = true;
                            }
                        } else if prev_ty == StatementType::FunctionCall {
                            pull_in = true;
                        }

                        if pull_in {
                            let prev_expr = prev
                                .borrow()
                                .assignment
                                .expressions
                                .last()
                                .copied()
                                .flatten();
                            let prev_label = prev.borrow().instruction.label;
                            let cur_open = stmt.borrow().assignment.open_slots.len();
                            {
                                let mut s = stmt.borrow_mut();
                                s.assignment
                                    .expressions
                                    .insert(cur_open, prev_expr);
                                s.instruction.label = prev_label;
                            }
                            i -= 1;
                            block.remove(i);
                            continue;
                        }

                        // Multres expression-list handling (C++ 1516-1529):
                        // only when prev is an ASSIGNMENT with != 1 variables.
                        if prev_ty == StatementType::Assignment {
                            let pv = prev.borrow().assignment.variables.clone();
                            if pv.len() != 1 {
                                let exprs = stmt.borrow().assignment.expressions.clone();
                                let os_len = stmt.borrow().assignment.open_slots.len();
                                let back_slot = exprs
                                    .last()
                                    .and_then(|e| *e)
                                    .map(|e| self.expr_slot(e));
                                self.elim_assert(
                                    exprs.len() == os_len
                                        && back_slot == Some(pv[pv.len() - 1].slot),
                                    "Invalid multres expression list assignment",
                                );
                                loop {
                                    // remove_scope + pop open slot
                                    let back = stmt
                                        .borrow()
                                        .assignment
                                        .expressions
                                        .last()
                                        .and_then(|e| *e);
                                    if let Some(be) = back {
                                        let (bslot, bscope) =
                                            match &self.expressions[be].borrow().data {
                                                ExpressionData::Variable(v) => {
                                                    (v.slot, v.slot_scope.clone())
                                                }
                                                _ => (0, None),
                                            };
                                        function.borrow_mut().slot_scope_collector.remove_scope(
                                            bslot,
                                            bscope.unwrap_or_default(),
                                        );
                                    }
                                    stmt.borrow_mut().assignment.open_slots.pop();

                                    let mismatch = {
                                        let exprs =
                                            stmt.borrow().assignment.expressions.clone();
                                        match exprs.last().and_then(|e| *e) {
                                            Some(be) => {
                                                self.expr_slot(be) != pv[0].slot
                                            }
                                            None => true,
                                        }
                                    };
                                    if mismatch {
                                        stmt.borrow_mut()
                                            .assignment
                                            .expressions
                                            .pop();
                                        continue;
                                    }

                                    let prev_expr = prev
                                        .borrow()
                                        .assignment
                                        .expressions
                                        .last()
                                        .copied()
                                        .flatten();
                                    let prev_label = prev.borrow().instruction.label;
                                    {
                                        let mut s = stmt.borrow_mut();
                                        let last = s.assignment.expressions.len() - 1;
                                        s.assignment.expressions[last] = prev_expr;
                                        s.instruction.label = prev_label;
                                    }
                                    i -= 1;
                                    block.remove(i);
                                    break;
                                }
                            }
                        }

                        // Rebuild open slots: openSlots[j] = &expressions[j].
                        {
                            let exprs = stmt.borrow().assignment.expressions.clone();
                            let mut s = stmt.borrow_mut();
                            let n = s
                                .assignment
                                .open_slots
                                .len()
                                .min(exprs.len());
                            for j in 0..n {
                                if let Some(e) = exprs[j] {
                                    s.assignment.open_slots[j] = e;
                                }
                            }
                        }
                        break;
                    }
                }
                StatementType::Assignment => {
                    // Open-slot redirects (C++ 1537-1594).
                    let last_var = stmt.borrow().assignment.variables.last().cloned();
                    if let Some(lv) = last_var {
                        match lv.ty {
                            VariableType::Slot => {
                                let exprs = stmt.borrow().assignment.expressions.clone();
                                let os = stmt.borrow().assignment.open_slots.len();
                                let back = exprs.last().and_then(|e| *e);
                                let is_bin = back.map(|b| {
                                    matches!(
                                        &self.expressions[b].borrow().data,
                                        ExpressionData::BinaryOperation(op)
                                            if op.ty != crate::ast::types::BinaryOp::Concatenation
                                    )
                                }).unwrap_or(false);
                                if is_bin
                                    && os == 2
                                    && i >= 2
                                    && !function
                                        .borrow()
                                        .is_valid_label(stmt.borrow().instruction.label)
                                {
                                    let prev_idx = block[i - 1].unwrap();
                                    let prev = Rc::clone(&self.statements[prev_idx]);
                                    let prev2_idx = block[i - 2].unwrap();
                                    let prev2 = Rc::clone(&self.statements[prev2_idx]);
                                    let ok = prev.borrow().ty == StatementType::Assignment
                                        && prev2.borrow().ty == StatementType::Assignment
                                        && {
                                            let pv = prev.borrow().assignment.variables.clone();
                                            let pv2 = prev2.borrow().assignment.variables.clone();
                                            let left_ok = pv.len() == 1
                                                && pv[0].ty == VariableType::Slot
                                                && self.sc_usages(&function, &pv[0].slot_scope) == 1;
                                            let right_ok = pv2.len() == 1
                                                && pv2[0].ty == VariableType::Slot
                                                && self.sc_usages(&function, &pv2[0].slot_scope) == 1;
                                            // operand slots
                                            let (ls, rs) = {
                                                let be = back.unwrap();
                                                match &self.expressions[be].borrow().data {
                                                    ExpressionData::BinaryOperation(op) => {
                                                        let ls = op.left_operand.map(|l| self.expr_slot(l)).unwrap_or(u8::MAX);
                                                        let rs = op.right_operand.map(|r| self.expr_slot(r)).unwrap_or(u8::MAX);
                                                        (ls, rs)
                                                    }
                                                    _ => (u8::MAX, u8::MAX),
                                                }
                                            };
                                            // prev's expression must be a NUMBER constant
                                            let prev_num = {
                                                let pe = prev.borrow().assignment.expressions.last().and_then(|e| *e);
                                                pe.map(|pe| self.get_constant_type(pe) == ConstantType::Number).unwrap_or(false)
                                            };
                                            left_ok
                                                && right_ok
                                                && pv[0].slot == ls
                                                && pv2[0].slot == rs
                                                && prev_num
                                        };
                                    if ok {
                                        stmt.borrow_mut().assignment.open_slots.swap(0, 1);
                                    }
                                }
                            }
                            VariableType::TableIndex => {
                                // C++ 1560-1594.
                                let cond_ok = i >= 3
                                    && !lv.is_multres
                                    && lv.table_index.is_some()
                                    && lv.table.is_some()
                                    && {
                                        let ti = lv.table_index.unwrap();
                                        matches!(
                                            &self.expressions[ti].borrow().data,
                                            ExpressionData::Variable(_)
                                        )
                                    }
                                    && !function
                                        .borrow()
                                        .is_valid_label(stmt.borrow().instruction.label)
                                    && !function
                                        .borrow()
                                        .is_valid_label(
                                            self.statements[block[i - 1].unwrap()].borrow().instruction.label,
                                        )
                                    && !function
                                        .borrow()
                                        .is_valid_label(
                                            self.statements[block[i - 2].unwrap()].borrow().instruction.label,
                                        );
                                if cond_ok {
                                    let prev_idx = block[i - 1].unwrap();
                                    let prev = Rc::clone(&self.statements[prev_idx]);
                                    let prev2_idx = block[i - 2].unwrap();
                                    let prev2 = Rc::clone(&self.statements[prev2_idx]);
                                    let prev3_idx = block[i - 3].unwrap();
                                    let prev3 = Rc::clone(&self.statements[prev3_idx]);
                                    let ti = lv.table_index.unwrap();
                                    let ti_slot = self.expr_slot(ti);
                                    let value_expr =
                                        stmt.borrow().assignment.expressions.last().and_then(|e| *e);
                                    let table_slot =
                                        lv.table.map(|t| self.expr_slot(t)).unwrap_or(u8::MAX);

                                    let pv = prev.borrow().assignment.variables.clone();
                                    let pv2 = prev2.borrow().assignment.variables.clone();
                                    let pv3 = prev3.borrow().assignment.variables.clone();

                                    // One short-circuit chain (C++ reads blindly;
                                    // guards below make mismatches simply false).
                                    let ok = pv.len() == 1
                                        && pv[0].ty == VariableType::Slot
                                        && pv[0].slot == ti_slot
                                        && self.sc_usages(&function, &pv[0].slot_scope) == 1
                                        && pv2.len() == 1
                                        && pv2[0].ty == VariableType::Slot
                                        && self.sc_usages(&function, &pv2[0].slot_scope) == 1
                                        && value_expr
                                            .map(|v| pv2[0].slot == self.expr_slot(v))
                                            .unwrap_or(false)
                                        && {
                                            // prev's expr must have a constant type;
                                            // prev2's must be invalid or prev's NIL.
                                            let pe = prev.borrow().assignment.expressions.last().and_then(|e| *e);
                                            let pe2 = prev2.borrow().assignment.expressions.last().and_then(|e| *e);
                                            let c1 = pe.map(|e| self.get_constant_type(e)).unwrap_or(ConstantType::Invalid);
                                            let c2 = pe2.map(|e| self.get_constant_type(e)).unwrap_or(ConstantType::Invalid);
                                            c1 != ConstantType::Invalid
                                                && (c2 == ConstantType::Invalid || c1 == ConstantType::Nil)
                                        }
                                        && prev3.borrow().assignment.is_table_constructor
                                        && pv3.len() == 1
                                        && pv3[0].ty == VariableType::Slot
                                        && pv3[0].slot == table_slot
                                        && prev3.borrow().assignment.expressions.last().and_then(|e| *e)
                                            .map(|e| {
                                                matches!(
                                                    &self.expressions[e].borrow().data,
                                                    ExpressionData::Table(t) if t.multres_field.is_none()
                                                )
                                            })
                                            .unwrap_or(false)
                                        && (lv.is_multres
                                            || !self.has_self_reference(pv[0].slot, ti))
                                        && value_expr
                                            .map(|v| !self.has_self_reference(pv[0].slot, v))
                                            .unwrap_or(true)
                                        && stmt.borrow().assignment.open_slots.len() == 2;

                                    if ok {
                                        stmt.borrow_mut().assignment.open_slots.swap(0, 1);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }

            // ---- main elimination (C++ 1596-1673) ----
            let upvalue_decl_case = {
                let os = stmt.borrow().assignment.open_slots.clone();
                stmt_ty == StatementType::Declaration
                    && os.len() == 1
                    && i > 0
                    && {
                        let last_open = os[0];
                        let usages = match &self.expressions[last_open].borrow().data {
                            ExpressionData::Variable(v) => {
                                self.sc_usages(&function, &v.slot_scope)
                            }
                            _ => 0,
                        };
                        usages > 1
                    }
                    && {
                        let prev_idx = block[i - 1].unwrap();
                        let prev = &self.statements[prev_idx];
                        prev.borrow().ty == StatementType::Assignment
                            && prev.borrow().assignment.variables.len() == 1
                            && prev.borrow().assignment.variables[0].ty
                                == VariableType::Slot
                            && prev.borrow().function.is_some()
                            && prev
                                .borrow()
                                .function
                                .map(|fi| {
                                    self.functions[fi].borrow().assignment_slot_is_upvalue
                                })
                                .unwrap_or(false)
                            && prev.borrow().assignment.variables[0].slot
                                == {
                                    match &self.expressions[os[0]].borrow().data {
                                        ExpressionData::Variable(v) => v.slot,
                                        _ => u8::MAX,
                                    }
                                }
                    }
            };

            if upvalue_decl_case {
                let prev_idx = block[i - 1].unwrap();
                let prev = Rc::clone(&self.statements[prev_idx]);
                let os = stmt.borrow().assignment.open_slots.clone();
                let last_open = os[0];
                // *openSlots.back() = block[i-1]->expressions.back()
                let prev_expr = prev
                    .borrow()
                    .assignment
                    .expressions
                    .last()
                    .copied()
                    .flatten();
                if let Some(pe) = prev_expr {
                    self.replace_member_expr(stmt_idx, last_open, pe);
                }
                // *prevVar->slotScope = *declVar->slotScope (scope redirect)
                let decl_live = stmt
                    .borrow()
                    .assignment
                    .variables
                    .last()
                    .and_then(|v| v.slot_scope.clone())
                    .and_then(|r| {
                        let f = function.borrow();
                        Some(f.slot_scope_collector.resolve(&r))
                    });
                let prev_ref = prev.borrow().assignment.variables[0].slot_scope;
                if let (Some(t), Some(val)) = (prev_ref, decl_live) {
                    self.sc_redirect(&function, &t, val);
                }
                let prev_label = prev.borrow().instruction.label;
                stmt.borrow_mut().instruction.label = prev_label;
                i -= 1;
                let prev_slot = prev.borrow().assignment.variables[0].slot;
                let prev_scope = prev.borrow().assignment.variables[0].slot_scope;
                function
                    .borrow_mut()
                    .slot_scope_collector
                    .remove_scope(prev_slot, prev_scope.unwrap_or_default());
                block.remove(i);
            } else {
                // Main inlining loop (C++ 1610-1673).
                let mut j = stmt.borrow().assignment.open_slots.len();
                while j > 0 {
                    j -= 1;
                    // Loop-header conditions, re-evaluated every iteration.
                    if i == 0 {
                        break;
                    }
                    if function
                        .borrow()
                        .is_valid_label(stmt.borrow().instruction.label)
                    {
                        break;
                    }
                    let prev_idx = block[i - 1].unwrap();
                    let prev = Rc::clone(&self.statements[prev_idx]);
                    if prev.borrow().ty != StatementType::Assignment {
                        break;
                    }
                    let prev_vars = prev.borrow().assignment.variables.clone();
                    if prev_vars.len() != 1 || prev_vars[0].ty != VariableType::Slot {
                        break;
                    }
                    if self.sc_usages(&function, &prev_vars[0].slot_scope) != 1 {
                        break;
                    }

                    // Method-call special case (C++ 1619-1648).
                    let method_case = {
                        let os = stmt.borrow().assignment.open_slots.clone();
                        j == 1
                            && os.len() >= 2
                            && stmt.borrow().assignment.is_potential_method
                            && i >= 2
                            && !function
                                .borrow()
                                .is_valid_label(prev.borrow().instruction.label)
                            && prev.borrow().assignment.variables.last().map(|v| {
                                os.first().map(|oe| {
                                    match &self.expressions[*oe].borrow().data {
                                        ExpressionData::Variable(ov)
                                            if ov.ty == VariableType::Slot =>
                                            Some(ov.slot),
                                        _ => None,
                                    }
                                }).flatten()
                                    .map(|s| v.slot == s)
                                    .unwrap_or(false)
                            }).unwrap_or(false)
                            && prev
                                .borrow()
                                .assignment
                                .expressions
                                .last()
                                .and_then(|e| *e)
                                .map(|pe| {
                                    // pe must be a VARIABLE(TableIndex) whose table
                                    // is a VARIABLE(Slot) and tableIndex a name constant.
                                    let pd = &self.expressions[pe].borrow().data;
                                    match pd {
                                        ExpressionData::Variable(v)
                                            if v.ty == VariableType::TableIndex =>
                                        {
                                            let table_ok = v.table.map(|t| {
                                                matches!(
                                                    &self.expressions[t].borrow().data,
                                                    ExpressionData::Variable(tv)
                                                        if tv.ty == VariableType::Slot
                                                )
                                            }).unwrap_or(false);
                                            let idx_ok = v.table_index.map(|ti| {
                                                match &self.expressions[ti].borrow().data {
                                                    ExpressionData::Constant(c) => c.is_name,
                                                    _ => false,
                                                }
                                            }).unwrap_or(false);
                                            table_ok && idx_ok
                                        }
                                        _ => false,
                                    }
                                })
                                .unwrap_or(false)
                            && {
                                let prev2 = &self.statements[block[i - 2].unwrap()];
                                let pv2 = prev2.borrow().assignment.variables.clone();
                                let at_j_slot = os.get(1).and_then(|oe| {
                                    match &self.expressions[*oe].borrow().data {
                                        ExpressionData::Variable(ov) => Some(ov.slot),
                                        _ => None,
                                    }
                                });
                                prev2.borrow().ty == StatementType::Assignment
                                    && pv2.len() == 1
                                    && pv2[0].ty == VariableType::Slot
                                    && self.sc_usages(&function, &pv2[0].slot_scope) == 1
                                    && at_j_slot.map(|s| pv2[0].slot == s).unwrap_or(false)
                                    && prev2
                                        .borrow()
                                        .assignment
                                        .expressions
                                        .last()
                                        .and_then(|e| *e)
                                        .map(|pe2| {
                                            // pe2 must be VARIABLE(Slot) with slot ==
                                            // prev's expression variable's table slot.
                                            let prev_table_slot = prev
                                                .borrow()
                                                .assignment
                                                .expressions
                                                .last()
                                                .and_then(|e| *e)
                                                .and_then(|pe| {
                                                    match &self.expressions[pe].borrow().data {
                                                        ExpressionData::Variable(v)
                                                            if v.ty == VariableType::TableIndex =>
                                                        {
                                                            v.table.map(|t| self.expr_slot(t))
                                                        }
                                                        _ => None,
                                                    }
                                                })
                                                .unwrap_or(u8::MAX);
                                            matches!(
                                                &self.expressions[pe2].borrow().data,
                                                ExpressionData::Variable(v)
                                                    if v.ty == VariableType::Slot
                                                        && v.slot == prev_table_slot
                                            )
                                        })
                                        .unwrap_or(false)
                            }
                    };

                    if method_case {
                        let prev1 = Rc::clone(&self.statements[block[i - 1].unwrap()]);
                        let prev2 = Rc::clone(&self.statements[block[i - 2].unwrap()]);
                        // isMethod = true; erase first argument.
                        if stmt_ty == StatementType::Return {
                            if let Some(mr) =
                                stmt.borrow().assignment.multres_return
                            {
                                let mut e = self.expressions[mr].borrow_mut();
                                if let ExpressionData::FunctionCall(fc) = &mut e.data {
                                    fc.is_method = true;
                                    if !fc.arguments.is_empty() {
                                        fc.arguments.remove(0);
                                    }
                                }
                            }
                        } else if let Some(be) =
                            stmt.borrow().assignment.expressions.last().and_then(|e| *e)
                        {
                            let mut e = self.expressions[be].borrow_mut();
                            if let ExpressionData::FunctionCall(fc) = &mut e.data {
                                fc.is_method = true;
                                if !fc.arguments.is_empty() {
                                    fc.arguments.remove(0);
                                }
                            }
                        }
                        // openSlots: erase at j, insert prev1's table member at front.
                        let table_expr = prev1
                            .borrow()
                            .assignment
                            .expressions
                            .last()
                            .and_then(|e| *e)
                            .and_then(|pe| {
                                match &self.expressions[pe].borrow().data {
                                    ExpressionData::Variable(v) => v.table,
                                    _ => None,
                                }
                            });
                        {
                            let mut s = stmt.borrow_mut();
                            if j < s.assignment.open_slots.len() {
                                s.assignment.open_slots.remove(j);
                            }
                            if let Some(te) = table_expr {
                                s.assignment.open_slots.insert(0, te);
                            }
                        }
                        // remove_scope(prev2 var)
                        let p2_slot = prev2.borrow().assignment.variables[0].slot;
                        let p2_scope = prev2.borrow().assignment.variables[0].slot_scope;
                        function
                            .borrow_mut()
                            .slot_scope_collector
                            .remove_scope(p2_slot, p2_scope.unwrap_or_default());
                        // prev1.label = prev2.label
                        let p2_label = prev2.borrow().instruction.label;
                        prev1.borrow_mut().instruction.label = p2_label;
                        // usages-- on prev2's expression variable scope.
                        if let Some(pe2) = prev2
                            .borrow()
                            .assignment
                            .expressions
                            .last()
                            .and_then(|e| *e)
                        {
                            let scope =
                                match &self.expressions[pe2].borrow().data {
                                    ExpressionData::Variable(v) => v.slot_scope.clone(),
                                    _ => None,
                                };
                            if let Some(r) = scope {
                                let resolved = {
                                    let f = function.borrow();
                                    f.slot_scope_collector.resolve(&r)
                                };
                                let f = function.borrow();
                                if let Some(s) =
                                    f.slot_scope_collector.scopes.get(resolved.scope)
                                {
                                    let cur = s.borrow().usages;
                                    s.borrow_mut().usages = cur.wrapping_sub(1);
                                }
                            }
                        }
                        i -= 1;
                        block.remove(i - 1);
                        // Falls through to the slot check below (as in C++).
                    }

                    // Slot check + inline (C++ 1650-1672).
                    let open_expr = stmt
                        .borrow()
                        .assignment
                        .open_slots
                        .get(j)
                        .copied();
                    let Some(open_expr) = open_expr else { continue };
                    let open_slot = self.expr_slot(open_expr);
                    let open_is_multres =
                        match &self.expressions[open_expr].borrow().data {
                            ExpressionData::Variable(v) => v.is_multres,
                            _ => false,
                        };
                    if prev_vars[0].slot != open_slot {
                        continue;
                    }
                    self.elim_assert(
                        prev_vars[0].is_multres == open_is_multres,
                        "Multres type mismatch when trying to eliminate slot",
                    );

                    // expression = *openSlots[j]; *openSlots[j] = prev expr.
                    let prev_expr = prev
                        .borrow()
                        .assignment
                        .expressions
                        .last()
                        .copied()
                        .flatten();
                    if let Some(pe) = prev_expr {
                        self.replace_member_expr(stmt_idx, open_expr, pe);
                    }

                    // allowedConstantType guard for j == 0.
                    if j == 0 {
                        let allowed = stmt.borrow().assignment.allowed_constant_type;
                        if allowed != ConstantType::Number {
                            let back = stmt
                                .borrow()
                                .assignment
                                .expressions
                                .last()
                                .and_then(|e| *e);
                            if let Some(be) = back {
                                if self.get_constant_type(be) > allowed {
                                    // Revert and stop.
                                    if let Some(pe) = prev_expr {
                                        self.replace_member_expr(
                                            stmt_idx, pe, open_expr,
                                        );
                                    }
                                    break;
                                }
                            }
                        }
                    }

                    // Keep the open-slot index in sync with the member content:
                    // C++ reads through the `Expression**` handle, so every
                    // later consumer (notably the multres assert below) sees
                    // the inlined expression.
                    if let Some(pe) = prev_expr {
                        stmt.borrow_mut().assignment.open_slots[j] = pe;
                    }

                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .remove_scope(
                            prev_vars[0].slot,
                            prev_vars[0].slot_scope.unwrap_or_default(),
                        );
                    let prev_label = prev.borrow().instruction.label;
                    stmt.borrow_mut().instruction.label = prev_label;
                    i -= 1;
                    block.remove(i);
                }
            }

            // ---- multres assert (C++ 1675-1678) ----
            {
                let os = stmt.borrow().assignment.open_slots.clone();
                if let Some(last) = os.last() {
                    let is_multres_var = matches!(
                        &self.expressions[*last].borrow().data,
                        ExpressionData::Variable(v) if v.is_multres
                    );
                    self.elim_assert(!is_multres_var, "Unable to eliminate multres slot");
                }
            }

            // ---- recursion switch (C++ 1680-2040) ----
            match stmt_ty {
                StatementType::NumericFor | StatementType::GenericFor => {
                    let fn_clone = Rc::clone(function);
                    let mut inner = self.statements[stmt_idx].borrow().block.clone();
                    self.eliminate_slots(&fn_clone, &mut inner, None);
                    self.statements[stmt_idx].borrow_mut().block = inner;
                }
                StatementType::Loop | StatementType::Declaration => {
                    let fn_clone = Rc::clone(function);
                    let mut inner = self.statements[stmt_idx].borrow().block.clone();
                    let info = BlockInfo::new(block.as_slice(), i, previous_block);
                    self.eliminate_slots(&fn_clone, &mut inner, Some(&info));
                    self.statements[stmt_idx].borrow_mut().block = inner;
                }
                StatementType::Assignment => {
                    if stmt.borrow().assignment.variables.len() == 1 {
                        let last_var = stmt.borrow().assignment.variables[0].clone();
                        match last_var.ty {
                            VariableType::Slot => {
                                i = self.elim_assignment_slot_case(
                                    function,
                                    block,
                                    i,
                                    previous_block,
                                    stmt_idx,
                                );
                            }
                            VariableType::TableIndex => {
                                // Table-constructor folding (C++ 1978-2036).
                                let cond_ok = i > 0
                                    && !function
                                        .borrow()
                                        .is_valid_label(stmt.borrow().instruction.label)
                                    && {
                                        let prev_idx = block[i - 1].unwrap();
                                        let prev = &self.statements[prev_idx];
                                        let pv = prev.borrow().assignment.variables.clone();
                                        prev.borrow().ty == StatementType::Assignment
                                            && pv.len() == 1
                                            && pv[0].ty == VariableType::Slot
                                            && last_var
                                                .table
                                                .map(|t| pv[0].slot == self.expr_slot(t))
                                                .unwrap_or(false)
                                    };
                                let mut skip_assert = false;
                                if cond_ok {
                                    let prev_idx = block[i - 1].unwrap();
                                    let prev = Rc::clone(&self.statements[prev_idx]);
                                    let table_expr = last_var.table.unwrap();
                                    let prev_table_slot = self.expr_slot(table_expr);

                                    let c1 = prev.borrow().assignment.is_table_constructor;
                                    let c2 = prev
                                        .borrow()
                                        .assignment
                                        .expressions
                                        .last()
                                        .and_then(|e| *e)
                                        .map(|pe| {
                                            matches!(
                                                &self.expressions[pe].borrow().data,
                                                ExpressionData::Table(t)
                                                    if t.multres_field.is_none()
                                            )
                                        })
                                        .unwrap_or(false);
                                    let c3 = last_var.is_multres
                                        || {
                                            let ti = last_var.table_index;
                                            ti.map(|t| {
                                                self.get_constant_type(t)
                                                    <= ConstantType::Nil
                                            })
                                            .unwrap_or(false)
                                        }
                                        || {
                                            let ve = stmt
                                                .borrow()
                                                .assignment
                                                .expressions
                                                .last()
                                                .and_then(|e| *e);
                                            ve.map(|e| {
                                                self.get_constant_type(e)
                                                    == ConstantType::Invalid
                                            })
                                            .unwrap_or(false)
                                        };
                                    let c4 = last_var.is_multres
                                        || last_var
                                            .table_index
                                            .map(|t| {
                                                let pv = prev.borrow()
                                                    .assignment
                                                    .variables
                                                    .clone();
                                                !self.has_self_reference(
                                                    pv[0].slot,
                                                    t,
                                                )
                                            })
                                            .unwrap_or(true);
                                    let c5 = stmt
                                        .borrow()
                                        .assignment
                                        .expressions
                                        .last()
                                        .and_then(|e| *e)
                                        .map(|ve| {
                                            let pv = prev.borrow()
                                                .assignment
                                                .variables
                                                .clone();
                                            !self.has_self_reference(pv[0].slot, ve)
                                        })
                                        .unwrap_or(true);
                                    let fold = c1 && c2 && c3 && c4 && c5;

                                    if fold {
                                        let prev_expr = prev
                                            .borrow()
                                            .assignment
                                            .expressions
                                            .last()
                                            .and_then(|e| *e);
                                        if let Some(pe) = prev_expr {
                                            if last_var.is_multres {
                                                let mut e =
                                                    self.expressions[pe].borrow_mut();
                                                if let ExpressionData::Table(t) =
                                                    &mut e.data
                                                {
                                                    t.multres_index =
                                                        last_var.multres_index;
                                                    t.multres_field =
                                                        stmt.borrow()
                                                            .assignment
                                                            .expressions
                                                            .last()
                                                            .and_then(|x| *x);
                                                }
                                            } else if let Some(ti) = last_var.table_index {
                                                let is_string_key = matches!(
                                                    &self.expressions[ti].borrow().data,
                                                    ExpressionData::Constant(c)
                                                        if c.ty == ConstantKind::String
                                                );
                                                if is_string_key {
                                                    let key_string =
                                                        match &self.expressions[ti]
                                                            .borrow()
                                                            .data
                                                        {
                                                            ExpressionData::Constant(c) => {
                                                                c.string.clone()
                                                            }
                                                            _ => String::new(),
                                                        };
                                                    // Erase a nil-valued constant field
                                                    // with a matching key.
                                                    let mut pe_ref =
                                                        self.expressions[pe].clone();
                                                    {
                                                        let mut e = pe_ref.borrow_mut();
                                                        if let ExpressionData::Table(t) =
                                                            &mut e.data
                                                        {
                                                            let mut k =
                                                                t.constants_fields.len();
                                                            while k > 0 {
                                                                k -= 1;
                                                                let f =
                                                                    &t.constants_fields[k];
                                                                let key_ok = f.key.map(|key| {
                                                                        matches!(
                                                                            &self.expressions[key].borrow().data,
                                                                            ExpressionData::Constant(c)
                                                                                if c.ty == ConstantKind::String
                                                                                    && c.string == key_string
                                                                        )
                                                                    })
                                                                    .unwrap_or(false);
                                                                if !key_ok {
                                                                    continue;
                                                                }
                                                                let value_nil = f.value.map(|v| {
                                                                        matches!(
                                                                            &self.expressions[v].borrow().data,
                                                                            ExpressionData::Constant(c)
                                                                                if c.ty == ConstantKind::Nil
                                                                        )
                                                                    })
                                                                    .unwrap_or(false);
                                                                if value_nil {
                                                                    t.constants_fields.remove(k);
                                                                }
                                                                break;
                                                            }
                                                        }
                                                    }
                                                }
                                                let value_expr = stmt
                                                    .borrow()
                                                    .assignment
                                                    .expressions
                                                    .last()
                                                    .and_then(|e| *e);
                                                let mut pe_ref =
                                                    self.expressions[pe].clone();
                                                let mut em = pe_ref.borrow_mut();
                                                if let ExpressionData::Table(t) =
                                                    &mut em.data
                                                {
                                                    t.fields.push(
                                                        crate::ast::types::TableField {
                                                            key: Some(ti),
                                                            value: value_expr,
                                                        },
                                                    );
                                                }
                                            }
                                        }
                                        // usages-- on prev's variable scope.
                                        let pv = prev.borrow().assignment.variables.clone();
                                        if let Some(r) = pv[0].slot_scope.clone() {
                                            let resolved = {
                                                let f = function.borrow();
                                                f.slot_scope_collector.resolve(&r)
                                            };
                                            let f = function.borrow();
                                            if let Some(s) = f.slot_scope_collector
                                                .scopes
                                                .get(resolved.scope)
                                            {
                                                let cur = s.borrow().usages;
                                                s.borrow_mut().usages =
                                                    cur.wrapping_sub(1);
                                            }
                                        }
                                        block.remove(i);
                                        skip_assert = true;
                                        if i >= 2 {
                                            i -= 2;
                                            // Trailing `i += 1` gives the C++ net
                                            // effect (i -= 1, reprocess prev).
                                        } else {
                                            // i == 1 here (cond_ok requires i > 0).
                                            // C++ decrements its uint32_t loop counter
                                            // by 2: 1 - 2 underflows to 0xFFFFFFFF and
                                            // the loop's `i++` wraps it back to 0,
                                            // restarting the scan from the beginning of
                                            // the block. Reset to 0 and skip the trailing
                                            // increment to reproduce that.
                                            i = 0;
                                            continue;
                                        }
                                    } else {
                                        let prev_vars =
                                            prev.borrow().assignment.variables.clone();
                                        let simple = !last_var.is_multres
                                            && self.sc_usages(
                                                &function,
                                                &prev_vars[0].slot_scope,
                                            ) == 1;
                                        if simple {
                                            let prev_expr = prev
                                                .borrow()
                                                .assignment
                                                .expressions
                                                .last()
                                                .and_then(|e| *e);
                                            stmt.borrow_mut().assignment.variables[0]
                                                .table = prev_expr;
                                            function
                                                .borrow_mut()
                                                .slot_scope_collector
                                                .remove_scope(
                                                    prev_vars[0].slot,
                                                    prev_vars[0].slot_scope.unwrap_or_default(),
                                                );
                                            let prev_label = prev.borrow().instruction.label;
                                            stmt.borrow_mut().instruction.label = prev_label;
                                            i -= 1;
                                            block.remove(i);
                                            skip_assert = true;
                                        }
                                    }
                                }

                                if !skip_assert {
                                    self.elim_assert(
                                        !last_var.is_multres,
                                        "Unable to eliminate multres table index",
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }

            i += 1;
        }
    }
}

impl Ast {
    /// Port of the big `AST_STATEMENT_ASSIGNMENT` / `AST_VARIABLE_SLOT` case
    /// inside `eliminate_slots` (ast.cpp:1697-1977). Returns the (possibly
    /// updated) block index `i`.
    fn elim_assignment_slot_case(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &mut Vec<Option<usize>>,
        mut i: usize,
        previous_block: Option<&BlockInfo>,
        stmt_idx: usize,
    ) -> usize {
        let stmt = Rc::clone(&self.statements[stmt_idx]);
        let stmt_id = stmt.borrow().instruction.id;
        if stmt_id == INVALID_ID {
            return i;
        }

        let info = BlockInfo::new(block.as_slice(), i, previous_block);
        let target_label =
            self.get_label_from_next_statement(&function, &info, false, true);
        let extended_target_label =
            self.get_label_from_next_statement(&function, &info, true, true);
        if !function.borrow().is_valid_label(target_label) {
            return i;
        }
        let jump_front = function.borrow()
            .labels[target_label as usize].jump_ids.first().copied()
            .unwrap_or(INVALID_ID);
        if jump_front > stmt_id {
            return i;
        }

        let var_slot = stmt.borrow().assignment.variables[0].slot;
        let var_scope = stmt.borrow().assignment.variables[0].slot_scope.clone();
        if self.sc_usages(&function, &var_scope) < 2 {
            // C++ else-branch is a no-op (`//TODO`).
            return i;
        }

        let var_scope_begin = var_scope.as_ref().and_then(|r| {
            let f = function.borrow();
            let resolved = f.slot_scope_collector.resolve(r);
            f.slot_scope_collector.scopes.get(resolved.scope)
                .map(|s| s.borrow().scope_begin)
        }).unwrap_or(INVALID_ID);

        let self_ref = stmt.borrow().assignment.expressions.last()
            .and_then(|e| *e)
            .map(|e| self.has_self_reference(var_slot, e))
            .unwrap_or(false);

        let ext_bad = extended_target_label != target_label
            && extended_target_label != INVALID_ID
            && {
                let f = function.borrow();
                let t = f.labels[extended_target_label as usize].target;
                t <= stmt_id || t >= jump_front
            };
        if var_scope_begin >= jump_front || ext_bad || self_ref {
            return i;
        }

        let mut index = self.get_block_index_from_id(block, jump_front.wrapping_sub(1));
        if index == INVALID_ID as usize {
            return i;
        }

        // ---- switch (block[index]->type) ----
        {
            let idx_stmt_idx = block[index].unwrap();
            let idx_stmt = Rc::clone(&self.statements[idx_stmt_idx]);
            let idx_ty = idx_stmt.borrow().ty;
            match idx_ty {
                StatementType::Condition => {
                    let keep = if !idx_stmt.borrow().assignment.variables.is_empty() {
                        // variables present: keep only when the scope lines up
                        let vs = idx_stmt.borrow().assignment.variables.last()
                            .and_then(|v| v.slot_scope.clone());
                        let sb = vs.as_ref().and_then(|r| {
                            let f = function.borrow();
                            let resolved = f.slot_scope_collector.resolve(r);
                            f.slot_scope_collector.scopes.get(resolved.scope)
                                .map(|s| s.borrow().scope_begin)
                        }).unwrap_or(INVALID_ID);
                        sb == idx_stmt.borrow().instruction.id
                            && self.sc_same(&function, &vs, &var_scope)
                    } else {
                        let exprs = idx_stmt.borrow().assignment.expressions.clone();
                        let cond = index > 0
                            && exprs.len() == 1
                            && !function.borrow().is_valid_label(idx_stmt.borrow().instruction.label)
                            && {
                                let p_idx = block[index - 1].unwrap();
                                let p = Rc::clone(&self.statements[p_idx]);
                                let pv = p.borrow().assignment.variables.clone();
                                p.borrow().ty == StatementType::Assignment
                                    && pv.len() == 1
                                    && pv[0].ty == VariableType::Slot
                                    && {
                                        let ps = pv[0].slot_scope.clone();
                                        let sb = ps.as_ref().and_then(|r| {
                                            let f = function.borrow();
                                            let resolved = f.slot_scope_collector.resolve(r);
                                            f.slot_scope_collector.scopes.get(resolved.scope)
                                                .map(|s| s.borrow().scope_begin)
                                        }).unwrap_or(INVALID_ID);
                                        sb == p.borrow().instruction.id
                                    }
                                    && self.sc_same(&function, &pv[0].slot_scope, &var_scope)
                            };
                        !cond // keep index when the sub-condition holds
                    };
                    if !keep {
                        index = INVALID_ID as usize;
                    }
                }
                StatementType::Assignment => {
                    let pv = idx_stmt.borrow().assignment.variables.clone();
                    let vs = pv.last().and_then(|v| v.slot_scope.clone());
                    let sb = vs.as_ref().and_then(|r| {
                        let f = function.borrow();
                        let resolved = f.slot_scope_collector.resolve(r);
                        f.slot_scope_collector.scopes.get(resolved.scope)
                            .map(|s| s.borrow().scope_begin)
                    }).unwrap_or(INVALID_ID);
                    let back = idx_stmt.borrow().assignment.expressions.last()
                        .and_then(|e| *e);
                    let back_const_bad = back.map(|b| {
                        !matches!(&self.expressions[b].borrow().data,
                            ExpressionData::Constant(_))
                            || self.get_constant_type(b) == ConstantType::Invalid
                    }).unwrap_or(true);
                    let bad = pv.len() != 1
                        || pv[0].ty != VariableType::Slot
                        || sb != idx_stmt.borrow().instruction.id
                        || !self.sc_same(&function, &vs, &var_scope)
                        || (index != i.wrapping_sub(4) && back_const_bad);
                    if bad {
                        index = INVALID_ID as usize;
                    }
                }
                _ => {}
            }
        }

        if index == INVALID_ID as usize {
            return i;
        }
        let mut has_bool_construct = false;

        // ---- bool-construct detection (C++ 1746-1852) ----
        let expr_back = stmt.borrow().assignment.expressions.last()
            .and_then(|e| *e);
        let is_true_const = expr_back.map(|b| matches!(
            &self.expressions[b].borrow().data,
            ExpressionData::Constant(c) if c.ty == ConstantKind::True
        )).unwrap_or(false);
        let prev_is_goto_or_break = i >= 1 && {
            let p = self.statements[block[i - 1].unwrap()].borrow();
            p.ty == StatementType::Goto || p.ty == StatementType::Break
        };
        let bool_candidate = i >= 3
            && is_true_const
            && prev_is_goto_or_break
            && !function.borrow().is_valid_label(
                self.statements[block[i - 1].unwrap()].borrow().instruction.label)
            && self.statements[block[i - 1].unwrap()].borrow().instruction.ty == BC_OP::Jmp
            && {
                let t = self.statements[block[i - 1].unwrap()].borrow().instruction.target;
                t == function.borrow().labels[target_label as usize].target
            }
            && i >= 2
            && {
                let p2_idx = block[i - 2].unwrap();
                let p2 = self.statements[p2_idx].borrow();
                let pv2 = p2.assignment.variables.clone();
                let back2 = p2.assignment.expressions.last().and_then(|e| *e);
                p2.ty == StatementType::Assignment
                    && back2.map(|b| matches!(
                        &self.expressions[b].borrow().data,
                        ExpressionData::Constant(c) if c.ty == ConstantKind::False
                    )).unwrap_or(false)
                    && pv2.len() == 1
                    && pv2[0].ty == VariableType::Slot
                    && self.sc_same(&function, &pv2[0].slot_scope, &var_scope)
            };

        if bool_candidate {
            let i3_idx = block[i - 3].unwrap();
            let i3_stmt = Rc::clone(&self.statements[i3_idx]);
            match i3_stmt.borrow().ty {
                StatementType::Condition => {
                    let exprs = i3_stmt.borrow().assignment.expressions.clone();
                    if exprs.len() == 2
                        && i3_stmt.borrow().instruction.target == stmt.borrow().instruction.id
                    {
                        has_bool_construct = true;
                    }
                }
                StatementType::Goto | StatementType::Break => {
                    let ok = !(i < 5
                        || function.borrow().is_valid_label(i3_stmt.borrow().instruction.label)
                        || i3_stmt.borrow().instruction.ty != BC_OP::Jmp
                        || i3_stmt.borrow().instruction.target
                            != function.borrow().labels[extended_target_label as usize].target
                        || (!function.borrow().is_valid_label(stmt.borrow().instruction.label)
                            && !function.borrow().is_valid_label(
                                self.statements[block[i - 2].unwrap()].borrow().instruction.label))
                        || {
                            let p4_idx = block[i - 4].unwrap();
                            let p4 = self.statements[p4_idx].borrow();
                            let pv4 = p4.assignment.variables.clone();
                            !(p4.ty == StatementType::Assignment
                                && pv4.len() == 1
                                && pv4[0].ty == VariableType::Slot
                                && pv4[0].slot == var_slot)
                        });
                    if ok {
                        if index == i.wrapping_sub(2)
                            && !function.borrow().is_valid_label(stmt.borrow().instruction.label)
                        {
                            let l = self.statements[block[i - 2].unwrap()].borrow().instruction.label;
                            let front = function.borrow().labels[l as usize]
                                .jump_ids.first().copied().unwrap_or(INVALID_ID);
                            if front > self.statements[block[i - 2].unwrap()].borrow().instruction.id {
                                // break out of the GOTO/BREAK case
                            } else {
                                let new_index = self.get_block_index_from_id(
                                    block, front.wrapping_sub(1));
                                if new_index == INVALID_ID as usize {
                                    index = i.wrapping_sub(2);
                                } else {
                                    index = new_index;
                                }
                                has_bool_construct = true;
                            }
                        } else {
                            has_bool_construct = true;
                        }
                    }
                }
                _ => {}
            }

            if has_bool_construct {
                let mut abort = false;
                let li = stmt.borrow().instruction.label;
                let l2 = self.statements[block[i - 2].unwrap()].borrow().instruction.label;
                if (function.borrow().is_valid_label(li)
                    && function.borrow().labels[li as usize].jump_ids.last()
                        .map(|b| *b >= stmt.borrow().instruction.id)
                        .unwrap_or(false))
                    || (function.borrow().is_valid_label(l2)
                        && function.borrow().labels[l2 as usize].jump_ids.last()
                            .map(|b| *b >= self.statements[block[i - 2].unwrap()].borrow().instruction.id)
                            .unwrap_or(false))
                {
                    abort = true;
                }
                if !abort && function.borrow().is_valid_label(li) {
                    let jump_ids = function.borrow().labels[li as usize].jump_ids.clone();
                    for j in (0..jump_ids.len()).rev() {
                        let ti = self.get_block_index_from_id(block, jump_ids[j].wrapping_sub(1));
                        if ti == INVALID_ID as usize
                            || self.statements[block[ti].unwrap()].borrow().ty
                                != StatementType::Condition
                            || !self.statements[block[ti].unwrap()].borrow()
                                .assignment.variables.is_empty()
                        {
                            index = INVALID_ID as usize;
                            break;
                        }
                        if self.statements[block[ti].unwrap()].borrow()
                            .assignment.expressions.is_empty()
                        {
                            has_bool_construct = false;
                            break;
                        }
                    }
                }
                if !abort && has_bool_construct && function.borrow().is_valid_label(l2) {
                    let jump_ids = function.borrow().labels[l2 as usize].jump_ids.clone();
                    for j in (0..jump_ids.len()).rev() {
                        let ti = self.get_block_index_from_id(block, jump_ids[j].wrapping_sub(1));
                        if ti == INVALID_ID as usize
                            || self.statements[block[ti].unwrap()].borrow().ty
                                != StatementType::Condition
                        {
                            index = INVALID_ID as usize;
                            break;
                        }
                        let s = self.statements[block[ti].unwrap()].borrow();
                        if s.assignment.expressions.is_empty()
                            || !s.assignment.variables.is_empty()
                        {
                            has_bool_construct = false;
                            break;
                        }
                    }
                }
                if abort || index == INVALID_ID as usize {
                    return i;
                }
            }
        }

        // ---- index adjustment loop (C++ 1854-1869) ----
        {
            let mut j = i;
            while index != INVALID_ID as usize {
                let bid = block[j].map(|b| self.statements[b].borrow().instruction.id)
                    .unwrap_or(INVALID_ID);
                let iid = block[index].map(|b| self.statements[b].borrow().instruction.id)
                    .unwrap_or(INVALID_ID);
                if iid >= bid {
                    break;
                }
                let lj = self.statements[block[j].unwrap()].borrow().instruction.label;
                if function.borrow().is_valid_label(lj) {
                    let back_j = function.borrow().labels[lj as usize]
                        .jump_ids.last().copied().unwrap_or(0);
                    if back_j >= self.statements[block[j].unwrap()].borrow().instruction.id {
                        index = INVALID_ID as usize;
                        break;
                    }
                    loop {
                        let front = function.borrow().labels[lj as usize]
                            .jump_ids.first().copied().unwrap_or(0);
                        let cur_iid = block[index].map(|b| self.statements[b].borrow().instruction.id)
                            .unwrap_or(INVALID_ID);
                        if front < cur_iid {
                            if index == 0 {
                                index = INVALID_ID as usize;
                                break;
                            }
                            index -= 1;
                        } else {
                            break;
                        }
                    }
                    if index == INVALID_ID as usize {
                        break;
                    }
                }
                if j == 0 {
                    break;
                }
                j -= 1;
            }
        }

        if index == INVALID_ID as usize {
            return i;
        }

        // ---- fallthrough switch (C++ 1872-1879) ----
        {
            let idx_stmt_idx = block[index].unwrap();
            let idx_stmt = Rc::clone(&self.statements[idx_stmt_idx]);
            let bty = idx_stmt.borrow().ty;
            let falls = match bty {
                StatementType::Condition => idx_stmt.borrow().assignment.variables.is_empty(),
                StatementType::Goto | StatementType::Break => true,
                _ => false,
            };
            if falls {
                let t = idx_stmt.borrow().instruction.target;
                if t == function.borrow().labels[target_label as usize].target && index > 0 {
                    index -= 1;
                }
            }
        }

        // ---- condition building (C++ 1881-1937) ----
        let mut builder = ConditionBuilder::new(
            BuilderType::Assignment,
            target_label,
            if has_bool_construct { stmt.borrow().instruction.label } else { INVALID_ID },
            if has_bool_construct {
                self.statements[block[i - 2].unwrap()].borrow().instruction.label
            } else {
                INVALID_ID
            },
        );
        let target_index = if has_bool_construct {
            if self.statements[block[i - 3].unwrap()].borrow().ty == StatementType::Goto {
                i.wrapping_sub(4)
            } else {
                i.wrapping_sub(2)
            }
        } else {
            i
        };

        let mut j = index;
        let mut failed = false;
        while j < target_index {
            let j_stmt_idx = block[j].unwrap();
            let j_stmt = Rc::clone(&self.statements[j_stmt_idx]);
            let jty = j_stmt.borrow().ty;
            if jty == StatementType::Condition {
                let exprs = j_stmt.borrow().assignment.expressions.clone();
                let jt = j_stmt.borrow().instruction.target;
                let jt_id = j_stmt.borrow().instruction.id;
                let tl_target = function.borrow().labels[target_label as usize].target;
                let bad = jt <= jt_id
                    || jt > tl_target
                    || (if jt == tl_target {
                            j_stmt.borrow().assignment.variables.is_empty()
                                || {
                                    let vs = j_stmt.borrow().assignment.variables.last()
                                        .and_then(|v| v.slot_scope.clone());
                                    !self.sc_same(&function, &vs, &var_scope)
                                }
                                || exprs.last().and_then(|e| *e)
                                    .map(|e| self.has_self_reference(var_slot, e))
                                    .unwrap_or(false)
                        } else {
                            !j_stmt.borrow().assignment.variables.is_empty()
                        });
                if bad {
                    failed = true;
                    break;
                }
                let node_type = ConditionBuilder::get_node_type(
                    j_stmt.borrow().instruction.ty,
                    j_stmt.borrow().condition.swapped,
                );
                let tl = function.borrow().get_label_from_id(jt);
                builder.add_node(
                    node_type,
                    j_stmt.borrow().instruction.label,
                    tl,
                    ExpressionRef::Statement { statement: j_stmt_idx },
                    false,
                );
                j += 1;
                continue;
            } else if jty == StatementType::Assignment {
                let pv = j_stmt.borrow().assignment.variables.clone();
                let vs = pv.last().and_then(|v| v.slot_scope.clone());
                let exprs = j_stmt.borrow().assignment.expressions.clone();
                let bad = pv.len() != 1
                    || pv[0].ty != VariableType::Slot
                    || !self.sc_same(&function, &vs, &var_scope)
                    || exprs.last().and_then(|e| *e)
                        .map(|e| self.has_self_reference(var_slot, e))
                        .unwrap_or(false)
                    || j + 1 == target_index
                    || function.borrow().is_valid_label(
                        self.statements[block[j + 1].unwrap()].borrow().instruction.label);
                if bad {
                    failed = true;
                    break;
                }
                j += 1;
                let n_stmt_idx = block[j].unwrap();
                let n_stmt = Rc::clone(&self.statements[n_stmt_idx]);
                let nty = n_stmt.borrow().ty;
                if nty == StatementType::Condition {
                    let nexprs = n_stmt.borrow().assignment.expressions.clone();
                    let bad2 = n_stmt.borrow().instruction.target
                        != function.borrow().labels[target_label as usize].target
                        || !n_stmt.borrow().assignment.variables.is_empty()
                        || nexprs.len() != 1
                        || !matches!(&self.expressions[nexprs[0].unwrap_or(0)].borrow().data,
                            ExpressionData::Variable(v) if v.ty == VariableType::Slot)
                        || {
                            let sv = match &self.expressions[nexprs[0].unwrap_or(0)].borrow().data {
                                ExpressionData::Variable(v) => v.slot_scope.clone(),
                                _ => None,
                            };
                            !self.sc_same(&function, &sv, &var_scope)
                        };
                    if bad2 {
                        failed = true;
                        break;
                    }
                    let node_type = ConditionBuilder::get_node_type(
                        n_stmt.borrow().instruction.ty,
                        n_stmt.borrow().condition.swapped,
                    );
                    let tl = function.borrow().get_label_from_id(n_stmt.borrow().instruction.target);
                    // label/expressions come from block[j-1] (the assignment)
                    let p_stmt_idx = block[j - 1].unwrap();
                    builder.add_node(
                        node_type,
                        self.statements[p_stmt_idx].borrow().instruction.label,
                        tl,
                        ExpressionRef::Statement { statement: p_stmt_idx },
                        false,
                    );
                    j += 1;
                    continue;
                } else if nty == StatementType::Goto || nty == StatementType::Break {
                    let p_stmt_idx = block[j - 1].unwrap();
                    let p_stmt = Rc::clone(&self.statements[p_stmt_idx]);
                    let pback = p_stmt.borrow().assignment.expressions.last()
                        .and_then(|e| *e);
                    let bad2 = function.borrow().is_valid_label(n_stmt.borrow().instruction.label)
                        || n_stmt.borrow().instruction.ty != BC_OP::Jmp
                        || n_stmt.borrow().instruction.target
                            != function.borrow().labels[target_label as usize].target
                        || !pback.map(|b| matches!(
                            &self.expressions[b].borrow().data,
                            ExpressionData::Constant(_)))
                            .unwrap_or(false)
                        || pback.map(|b| self.get_constant_type(b) == ConstantType::Invalid)
                            .unwrap_or(true);
                    if bad2 {
                        failed = true;
                        break;
                    }
                    let ct = pback.map(|b| match &self.expressions[b].borrow().data {
                        ExpressionData::Constant(c) => c.ty,
                        _ => ConstantKind::Nil,
                    }).unwrap_or(ConstantKind::Nil);
                    let node_type = match ct {
                        ConstantKind::Nil | ConstantKind::False => NodeType::FalsyTest,
                        ConstantKind::True | ConstantKind::String | ConstantKind::Number => {
                            NodeType::TruthyTest
                        }
                        _ => {
                            // C++ adds no node for unhandled constant kinds.
                            j += 1;
                            continue;
                        }
                    };
                    let tl = function.borrow().get_label_from_id(n_stmt.borrow().instruction.target);
                    builder.add_node(
                        node_type,
                        p_stmt.borrow().instruction.label,
                        tl,
                        ExpressionRef::Statement { statement: p_stmt_idx },
                        false,
                    );
                    j += 1;
                    continue;
                } else {
                    failed = true;
                    break;
                }
            } else {
                failed = true;
                break;
            }
        }
        if failed {
            index = INVALID_ID as usize;
        }

        if !has_bool_construct {
            builder.add_node(
                NodeType::TruthyTest,
                stmt.borrow().instruction.label,
                target_label,
                ExpressionRef::Statement { statement: stmt_idx },
                false,
            );
        } else if self.statements[block[i - 3].unwrap()].borrow().ty == StatementType::Goto {
            let i4_idx = block[i - 4].unwrap();
            builder.add_node(
                NodeType::TruthyTest,
                self.statements[i4_idx].borrow().instruction.label,
                target_label,
                ExpressionRef::Statement { statement: i4_idx },
                false,
            );
        }

        if index != INVALID_ID as usize {
            let expr = builder.build_condition(self);
            let Some(expr) = expr else { return i; };
            stmt.borrow_mut().assignment.expressions
                .last_mut().map(|slot| *slot = Some(expr));

            // cleanup loop (C++ 1951-1965)
            for jj in index..i {
                let s_idx = block[jj].unwrap();
                let s = Rc::clone(&self.statements[s_idx]);
                let sty = s.borrow().ty;
                match sty {
                    StatementType::Condition => {
                        if s.borrow().instruction.target
                            == function.borrow().labels[target_label as usize].target
                        {
                            self.dec_scope_usages(&function, &var_scope);
                        }
                        let id = s.borrow().instruction.id;
                        let target = s.borrow().instruction.target;
                        function.borrow_mut().remove_jump(id.wrapping_add(1), target);
                        if !s.borrow().assignment.variables.is_empty() {
                            function.borrow_mut().remove_jump(id, id.wrapping_add(2));
                        }
                    }
                    StatementType::Goto | StatementType::Break => {
                        let id = s.borrow().instruction.id;
                        let target = s.borrow().instruction.target;
                        function.borrow_mut().remove_jump(id, target);
                    }
                    StatementType::Assignment => {
                        self.dec_scope_usages(&function, &var_scope);
                    }
                    _ => {}
                }
            }

            let new_label = self.statements[block[index].unwrap()].borrow().instruction.label;
            stmt.borrow_mut().instruction.label = new_label;
            stmt.borrow_mut().assignment.is_table_constructor = false;
            block.drain(index..i);
            i = index;
        }
        i
    }

    /// `(*var->slotScope)->usages--` (wrapping, like C++ uint32).
    fn dec_scope_usages(
        &self,
        function: &Rc<RefCell<Function>>,
        slot_scope: &Option<SlotScopeRef>,
    ) {
        if let Some(r) = slot_scope {
            let f = function.borrow();
            let resolved = f.slot_scope_collector.resolve(r);
            if let Some(s) = f.slot_scope_collector.scopes.get(resolved.scope) {
                let cur = s.borrow().usages;
                s.borrow_mut().usages = cur.wrapping_sub(1);
            }
        }
    }
}
