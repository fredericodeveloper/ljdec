//! Build passes for the AST, port of `ast.cpp`.
//!
//! These are the graph-rewriting passes that transform the flat instruction
//! list into structured Lua-like statements (assignments, if/else, loops,
//! declarations, etc.).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::bytecode::BC_OP;
use crate::bytecode::{BC_OP_JMP_BIAS, BC_UV_LOCAL, BC_VAR};
use crate::ast::condition::{BuilderType, ConditionBuilder, ExpressionRef, NodeType};
use crate::ast::types::{
    BlockInfo, ConstantKind, ConstantType, ExpressionData, ExpressionType, Function,
    Local, SlotScopeRef, Statement, StatementType, Variable, VariableType, BinaryOp,
    BinaryOperation, UnaryOp, INVALID_ID,
};
use crate::ast::Ast;

/// Result of one step of the forward-declaration traversal
/// (ast.cpp:3178-3212).
enum HoistStep {
    /// `break` — leave the traversal.
    Stop,
    /// `continue` — ascend the chain; the hoist target statement index.
    Ascend(usize),
}

impl Ast {
    // --- build passes ---

    /// Port of `build_functions`.
    pub fn build_functions(&mut self, function_idx: usize, function_counter: &mut u32) {
        {
            let mut f = self.functions[function_idx].borrow_mut();
            f.id = *function_counter;
        }
        *function_counter += 1;

        let fn_clone = Rc::clone(&self.functions[function_idx]);
        self.build_instructions(&fn_clone);
        if std::env::var("LJDEC_DEBUG_PARSE").is_ok() && function_idx == 0 {
            let f = self.functions[function_idx].borrow();
            eprintln!(
                "[DBG] fn0: proto_instrs={} has_debug_info={} locals={} block_len={} var_infos={}",
                f.prototype.instructions.len(),
                f.has_debug_info,
                f.locals.len(),
                f.block.len(),
                f.prototype.variable_infos.len()
            );
        }
        if let Ok(fn_str) = std::env::var("LJDEC_DEBUG_FN") {
            if fn_str.parse::<usize>().ok() == Some(function_idx) {
                let f = self.functions[function_idx].borrow();
                eprintln!(
                    "[FNDBG] fn{} level={} params={} framesize={} has_debug={} instrs={}",
                    function_idx,
                    f.level,
                    f.prototype.header.parameters,
                    f.prototype.header.framesize,
                    f.has_debug_info,
                    f.prototype.instructions.len()
                );
                for (i, ins) in f.prototype.instructions.iter().enumerate() {
                    eprintln!(
                        "  [{}] op={:?} a={} b={} c={} d={}",
                        i, ins.ty, ins.a, ins.b, ins.c, ins.d
                    );
                }
                for (li, l) in f.locals.iter().enumerate() {
                    eprintln!(
                        "  local[{}] base={} begin={} end={} names={:?}",
                        li, l.base_slot, l.scope_begin, l.scope_end, l.names
                    );
                }
                eprintln!("  --- final block tree (after build_instructions) ---");
                let block = f.block.clone();
                drop(f);
                self.dump_block_dbg(&block, 1);
            }
        }
        self.dump_ast_dbg("build_instructions", function_idx);

        if !self.functions[function_idx].borrow().has_debug_info {
            let mut f = self.functions[function_idx].borrow_mut();
            f.slot_scope_collector.build_upvalue_scopes();
        }

        let mut block = self.functions[function_idx].borrow().block.clone();
        let fn_clone = Rc::clone(&self.functions[function_idx]);
        self.build_slot_scopes(&fn_clone, &mut block, None);
        self.dump_ast_dbg("build_slot_scopes", function_idx);
        crate::error::assert(
            self.functions[function_idx]
                .borrow()
                .slot_scope_collector
                .assert_scopes_closed(),
            "Failed to close slot scopes",
            self.bytecode.file_path.clone(),
            crate::DEBUG_INFO!(),
        )
        .ok();
        self.functions[function_idx].borrow_mut().block = block;

        let mut block2 = self.functions[function_idx].borrow().block.clone();
        let fn_clone = Rc::clone(&self.functions[function_idx]);
        self.eliminate_slots(&fn_clone, &mut block2, None);
        self.dump_ast_dbg("eliminate_slots", function_idx);
        self.functions[function_idx].borrow_mut().block = block2;

        let mut block3 = self.functions[function_idx].borrow().block.clone();
        let fn_clone = Rc::clone(&self.functions[function_idx]);
        self.eliminate_conditions(&fn_clone, &mut block3, None);
        self.dump_ast_dbg("eliminate_conditions", function_idx);
        self.functions[function_idx].borrow_mut().block = block3;

        let mut block4 = self.functions[function_idx].borrow().block.clone();
        let fn_clone = Rc::clone(&self.functions[function_idx]);
        self.build_if_statements(&fn_clone, &mut block4, None);
        self.dump_ast_dbg("build_if_statements", function_idx);
        self.functions[function_idx].borrow_mut().block = block4;

        self.clean_up(function_idx);
        self.dump_ast_dbg("clean_up", function_idx);

        let children: Vec<usize> = self.functions[function_idx].borrow().child_functions.clone();
        for child_idx in children {
            self.build_functions(child_idx, function_counter);
        }
    }

    /// Dev-only AST dump gated by `LJDEC_DEBUG_AST` (level 0 functions, plus
    /// the function selected by `LJDEC_DEBUG_FN`).
    fn dump_ast_dbg(&self, pass: &str, function_idx: usize) {
        if std::env::var("LJDEC_DEBUG_AST").is_err() {
            return;
        }
        let level = self.functions[function_idx].borrow().level;
        let want_fn = std::env::var("LJDEC_DEBUG_FN")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            == Some(function_idx);
        if level != 0 && !want_fn {
            return;
        }
        eprintln!("=== {} ===", pass);
        if std::env::var("LJDEC_DEBUG_LABELS").is_ok() {
            let f = self.functions[function_idx].borrow();
            for (li, l) in f.labels.iter().enumerate() {
                eprintln!(
                    "  label[{}] target={} jump_ids={:?}",
                    li, l.target, l.jump_ids
                );
            }
            drop(f);
        }
        let block = self.functions[function_idx].borrow().block.clone();
        self.dump_block_dbg(&block, 0);
    }

    fn dump_block_dbg(&self, block: &[Option<usize>], depth: usize) {
        let pad = "  ".repeat(depth);
        for (i, s) in block.iter().enumerate() {
            let idx = match s {
                Some(x) => *x,
                None => {
                    eprintln!("{}[{}] NULL", pad, i);
                    continue;
                }
            };
            let st = self.statements[idx].borrow();
            let vars: Vec<String> = st
                .assignment
                .variables
                .iter()
                .map(|v| self.dump_var_dbg(v))
                .collect();
            eprintln!(
                "{}[{}] ty={:?} op={:?} id={} tgt={} lbl={} vars={:?} exprs={} open={} locals={:?} fwd={}",
                pad,
                i,
                st.ty,
                st.instruction.ty,
                st.instruction.id,
                st.instruction.target,
                st.instruction.label,
                vars,
                st.assignment.expressions.len(),
                st.assignment.open_slots.len(),
                st.locals,
                st.assignment.forward_declaration
            );
            if !st.block.is_empty() {
                eprintln!("{}block:", pad);
                self.dump_block_dbg(&st.block, depth + 1);
            }
        }
    }

    fn dump_var_dbg(&self, v: &Variable) -> String {
        match v.ty {
            VariableType::Slot | VariableType::Upvalue => {
                let name = v.slot_scope.map(|s| {
                    let f = self.functions.get(s.owner).map(|f| f.borrow());
                    match f {
                        Some(f) => {
                            let r = f.slot_scope_collector.resolve(&s);
                            f.slot_scope_collector
                                .scopes
                                .get(r.scope)
                                .map(|sc| sc.borrow().name.clone())
                                .unwrap_or_default()
                        }
                        None => String::new(),
                    }
                });
                format!("{}{}:'{}'", if v.ty == VariableType::Slot { "s" } else { "uv" }, v.slot, name.unwrap_or_default())
            }
            VariableType::Global => format!("g:'{}'", v.name),
            VariableType::TableIndex => "tblidx".to_string(),
        }
    }

    /// Port of `build_instructions`.
    fn build_instructions(&mut self, function: &Rc<RefCell<Function>>) {
        let proto_instrs = function.borrow().prototype.instructions.clone();
        let proto_params = function.borrow().prototype.header.parameters;
        let level = function.borrow().level;

        let mut block: Vec<Option<usize>> = Vec::with_capacity(proto_instrs.len());
        let mut upvalues: Vec<u8> = Vec::new();

        for (i, instr) in proto_instrs.iter().enumerate() {
            let stmt_idx = self.new_statement(StatementType::Instruction);
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            {
                let mut s = stmt.borrow_mut();
                s.instruction.ty = instr.ty;
                s.instruction.a = instr.a;
                s.instruction.b = instr.b;
                s.instruction.c = instr.c;
                s.instruction.d = instr.d;
                s.instruction.id = i as u32;
            }

            match instr.ty {
                BC_OP::FNew => {
                    let d = instr.d;
                    let parent_constants = function.borrow().prototype.constants.clone();
                    let child_idx = parent_constants
                        [parent_constants.len() - 1 - d as usize]
                        .child
                        .unwrap_or(0);
                    let child_proto = self.bytecode.prototypes[child_idx].clone();
                    let child_upvalues = self.bytecode.prototypes[child_idx].upvalues.clone();
                    let fn_clone = Rc::clone(function);
                    let child_fn_idx = self.new_function(&child_proto, level + 1);
                    // C++ (ast.cpp:81): `function.childFunctions.emplace_back(...)`.
                    function
                        .borrow_mut()
                        .child_functions
                        .push(child_fn_idx);

                    self.statements[stmt_idx].borrow_mut().function = Some(child_fn_idx);

                    let mut child_fn = self.functions[child_fn_idx].borrow_mut();
                    child_fn.upvalues.resize_with(child_upvalues.len(), Default::default);
                    // C++ iterates the prototype upvalues in reverse order.
                    for j in (0..child_upvalues.len()).rev() {
                        let uv = child_upvalues[j];
                        child_fn.upvalues[j].slot = (uv & !BC_UV_LOCAL) as u8;
                        if (uv & BC_UV_LOCAL) == 0 {
                            let parent_slot = child_fn.upvalues[j].slot;
                            child_fn.upvalues[j].slot_scope =
                                fn_clone
                                    .borrow()
                                    .upvalues
                                    .get(parent_slot as usize)
                                    .and_then(|u| u.slot_scope.clone());
                        } else {
                            child_fn.upvalues[j].is_local = true;
                            if child_fn.upvalues[j].slot >= proto_params {
                                upvalues.push(child_fn.upvalues[j].slot);
                            }
                        }
                    }
                    drop(child_fn);

                    if !upvalues.is_empty() {
                        fn_clone
                            .borrow_mut()
                            .slot_scope_collector
                            .add_upvalues(i as u32, std::mem::take(&mut upvalues));
                    }
                }
                BC_OP::CallMt
                | BC_OP::CallT
                | BC_OP::RetM
                | BC_OP::Ret
                | BC_OP::Ret0
                | BC_OP::Ret1 => {
                    stmt.borrow_mut().ty = StatementType::Return;
                }
                BC_OP::UcLo
                | BC_OP::IsNext
                | BC_OP::ForI
                | BC_OP::ForL
                | BC_OP::IterL
                | BC_OP::Loop
                | BC_OP::Jmp => {
                    // C++: `id + (d - BC_OP_JMP_BIAS + 1)`. Both `d` and the
                    // bias are uint16, so C++ promotes them to int and the
                    // offset may be negative for backward jumps; the sum with
                    // `id` then wraps in uint32. Computing the subtraction in
                    // u16 (a naive port) loses the sign and corrupts every
                    // backward jump (all loop backs).
                    let offset = instr.d as i32 - BC_OP_JMP_BIAS as i32 + 1;
                    let target = (i as u32).wrapping_add(offset as u32);
                    stmt.borrow_mut().instruction.target = target;
                }
                _ => {}
            }
            block.push(Some(stmt_idx));
        }

        function.borrow_mut().block = block;
        self.assign_debug_info(function);
    }

    /// Port of `assign_debug_info`.
    fn assign_debug_info(&mut self, function: &Rc<RefCell<Function>>) {
        if !function.borrow().has_debug_info {
            self.group_jumps(function);
            return;
        }

        let var_infos = function.borrow().prototype.variable_infos.clone();
        let params = function.borrow().prototype.header.parameters;

        let mut active_local_scopes: Vec<u32> = Vec::new();
        let mut param_names: Vec<String> = Vec::with_capacity(params as usize);

        for i in 0..params {
            param_names.push(var_infos[i as usize].name.clone());
            active_local_scopes.push(var_infos[i as usize].scope_end);
        }

        for i in params as usize..var_infos.len() {
            let vi = &var_infos[i];

            while !active_local_scopes.is_empty() && vi.scope_end > *active_local_scopes.last().unwrap() {
                active_local_scopes.pop();
            }

            if vi.ty != BC_VAR::Str {
                active_local_scopes.push(vi.scope_end);
                continue;
            }

            let locals = function.borrow().locals.clone();
            if !locals.is_empty()
                && vi.scope_begin == vi.scope_end
                && locals.last().unwrap().scope_end == vi.scope_end
            {
                let block = function.borrow().block.clone();
                let index = self.get_block_index_from_id(&block, vi.scope_begin);
                if index != INVALID_ID as usize {
                    let stmt = Rc::clone(&self.statements[block[index].unwrap()]);
                    let stmt_ty = stmt.borrow().instruction.ty;
                    let stmt_a = stmt.borrow().instruction.a;
                    let stmt_d = stmt.borrow().instruction.d;
                    let mut should_break = false;
                    if stmt_ty == BC_OP::KPri && stmt_d != 0 {
                        should_break = true;
                    }
                    if !should_break {
                        let count = if stmt_ty == BC_OP::KPri { stmt_a } else { stmt_d as u8 };
                        if (count as u32) < active_local_scopes.len() as u32 {
                            let back = locals.last().unwrap();
                            while active_local_scopes.len() != back.base_slot as usize {
                                active_local_scopes.pop();
                            }

                            let prev = &locals[locals.len() - 2];
                            let exclude = if prev.scope_begin == prev.scope_end {
                                prev.exclude_block
                            } else {
                                true
                            };
                            let mut new_local = Local::new();
                            new_local.base_slot = active_local_scopes.len() as u8;
                            new_local.scope_begin = vi.scope_begin;
                            new_local.scope_end = vi.scope_end;
                            new_local.exclude_block = exclude;
                            new_local.names.push(vi.name.clone());

                            let mut f = function.borrow_mut();
                            f.locals.push(new_local);
                            f.add_jump(vi.scope_begin, vi.scope_end + 1);
                        }
                    }
                }
            }

            let locals = function.borrow().locals.clone();
            if locals.is_empty()
                || vi.scope_begin != locals.last().unwrap().scope_begin
                || vi.scope_end != locals.last().unwrap().scope_end
            {
                let mut new_local = Local::new();
                new_local.base_slot = active_local_scopes.len() as u8;
                new_local.scope_begin = vi.scope_begin;
                new_local.scope_end = vi.scope_end;
                new_local.names.push(vi.name.clone());
                let mut f = function.borrow_mut();
                f.locals.push(new_local);
                f.add_jump(vi.scope_begin, vi.scope_end + 1);
            } else {
                function
                    .borrow_mut()
                    .locals
                    .last_mut()
                    .unwrap()
                    .names
                    .push(vi.name.clone());
            }
            active_local_scopes.push(
                function
                    .borrow()
                    .locals
                    .last()
                    .unwrap()
                    .scope_end,
            );
        }

        function.borrow_mut().parameter_names = param_names;
        self.group_jumps(function);
    }

    /// Port of `group_jumps`.
    fn group_jumps(&mut self, function: &Rc<RefCell<Function>>) {
        let mut block: Vec<Option<usize>> = function.borrow().block.clone();

        // First pass: group conditions
        let mut i = block.len();
        while i > 0 {
            i -= 1;
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            let instr_ty = stmt.borrow().instruction.ty;
            let instr_id = stmt.borrow().instruction.id;
            let instr_target = stmt.borrow().instruction.target;
            let instr_a = stmt.borrow().instruction.a;

            let needs_jump = matches!(
                instr_ty,
                BC_OP::IsTc | BC_OP::IsFc | BC_OP::IsLt | BC_OP::IsGe | BC_OP::IsLe
                    | BC_OP::IsGt | BC_OP::IsEqV | BC_OP::IsNeV | BC_OP::IsEqS
                    | BC_OP::IsNeS | BC_OP::IsEqN | BC_OP::IsNeN | BC_OP::IsEqP
                    | BC_OP::IsNeP | BC_OP::IsT | BC_OP::IsF
            );

            if needs_jump {
                if matches!(instr_ty, BC_OP::IsTc | BC_OP::IsFc) {
                    function.borrow_mut().add_jump(instr_id, instr_id + 2);
                }
                // C++ falls through ISTC/ISFC into the condition conversion below.
                if matches!(
                    instr_ty,
                    BC_OP::IsTc | BC_OP::IsFc
                        | BC_OP::IsLt | BC_OP::IsGe | BC_OP::IsLe | BC_OP::IsGt
                        | BC_OP::IsEqV | BC_OP::IsNeV | BC_OP::IsEqS
                        | BC_OP::IsNeS | BC_OP::IsEqN | BC_OP::IsNeN
                        | BC_OP::IsEqP | BC_OP::IsNeP | BC_OP::IsT | BC_OP::IsF
                ) {
                    let next_idx = i + 1;
                    let next_target = self.statements[block[next_idx].unwrap()]
                        .borrow()
                        .instruction
                        .target;
                    stmt.borrow_mut().ty = StatementType::Condition;
                    stmt.borrow_mut().instruction.target = next_target;
                    block.remove(next_idx);
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .add_jump(instr_id + 1, next_target);
                    continue;
                }
            }

            if instr_ty == BC_OP::UcLo {
                function
                    .borrow_mut()
                    .slot_scope_collector
                    .add_upvalue_close(instr_id, instr_target, instr_a);
            }
            if instr_ty == BC_OP::Jmp {
                stmt.borrow_mut().ty = StatementType::Goto;
            }
            if matches!(instr_ty, BC_OP::UcLo | BC_OP::Jmp | BC_OP::Loop) {
                function.borrow_mut().add_jump(instr_id, instr_target);
            }
        }

        // Second pass: assign labels
        let mut i = block.len();
        while i > 0 {
            i -= 1;
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            let instr_id = stmt.borrow().instruction.id;
            let label = function.borrow().get_label_from_id(instr_id);
            stmt.borrow_mut().instruction.label = label;

            let instr_ty = stmt.borrow().instruction.ty;
            let instr_d = stmt.borrow().instruction.d;
            let instr_target = stmt.borrow().instruction.target;
            let stmt_ty = stmt.borrow().ty;
            let instr_label = stmt.borrow().instruction.label;

            match instr_ty {
                BC_OP::UcLo => {
                    let next_ext_id = if i + 1 < block.len() {
                        Self::get_extended_id_from_statement(&self.statements[block[i + 1].unwrap()])
                    } else {
                        INVALID_ID
                    };
                    if instr_d == BC_OP_JMP_BIAS || instr_target == next_ext_id {
                        stmt.borrow_mut().ty = StatementType::Empty;
                        function.borrow_mut().remove_jump(instr_id, instr_target);
                    }
                }
                BC_OP::IterC => {
                    if instr_label != INVALID_ID {
                        let jump_ids = function.borrow().labels[instr_label as usize]
                            .jump_ids
                            .clone();
                        if let Some(&first_jump) = jump_ids.first() {
                            let index = self.get_block_index_from_id(&block, first_jump);
                            if index != INVALID_ID as usize {
                                let idx_stmt = &self.statements[block[index].unwrap()];
                                idx_stmt.borrow_mut().ty = StatementType::Instruction;
                                function.borrow_mut().remove_jump(
                                    idx_stmt.borrow().instruction.id,
                                    idx_stmt.borrow().instruction.target,
                                );
                            }
                        }
                    }
                }
                BC_OP::Jmp => {
                    if stmt_ty != StatementType::Goto {
                        continue;
                    }
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .add_jump(instr_id, instr_target);
                    let prev_is_jmp_bias = if i > 0 {
                        let prev_idx = block[i - 1].unwrap();
                        self.statements[prev_idx].borrow().instruction.ty == BC_OP::Jmp
                            && self.statements[prev_idx].borrow().instruction.d == BC_OP_JMP_BIAS
                    } else {
                        false
                    };
                    let label_jump_count = if instr_label != INVALID_ID {
                        function.borrow().labels[instr_label as usize].jump_ids.len()
                    } else {
                        0
                    };
                    if instr_target == instr_id
                        || i == 0
                        || !prev_is_jmp_bias
                        || (function.borrow().is_valid_label(instr_label) && label_jump_count > 1)
                    {
                        continue;
                    }
                    let prev_idx = block[i - 1].unwrap();
                    let prev_id = self.statements[prev_idx].borrow().instruction.id;
                    let prev_target = self.statements[prev_idx].borrow().instruction.target;
                    function.borrow_mut().remove_jump(prev_id, prev_target);
                    self.statements[prev_idx].borrow_mut().ty = StatementType::Condition;
                    self.statements[prev_idx].borrow_mut().instruction.target = instr_target;
                    block.remove(i);
                }
                _ => {}
            }
        }

        // Remove local scope jumps
        let locals = function.borrow().locals.clone();
        for local in &locals {
            function
                .borrow_mut()
                .remove_jump(local.scope_begin, local.scope_end + 1);
        }

        // Merge RETURN pairs / trailing RET0 (C++ ast.cpp:276-301).
        // C++ iterates `i` from `block.size()` down to 0.
        let start = block.len();
        let mut i = start;
        while i > 0 {
            i -= 1;
            let stmt_i = Rc::clone(&self.statements[block[i].unwrap()]);
            let mut merged = false;
            if i > 0 {
                let stmt_im1 = Rc::clone(&self.statements[block[i - 1].unwrap()]);
                let label = stmt_i.borrow().instruction.label;
                if stmt_i.borrow().ty == StatementType::Return
                    && stmt_im1.borrow().ty == StatementType::Return
                    && function.borrow().is_valid_label(label)
                    && function.borrow().labels[label as usize].jump_ids.len() == 1
                {
                    let jump_id = function.borrow().labels[label as usize]
                        .jump_ids
                        .last()
                        .copied()
                        .unwrap_or(INVALID_ID);
                    let index = self.get_block_index_from_id(&block, jump_id);
                    if index != INVALID_ID as usize {
                        let stmt_target = Rc::clone(&self.statements[block[index].unwrap()]);
                        if stmt_target.borrow().ty == StatementType::Goto
                            && stmt_target.borrow().instruction.ty == BC_OP::UcLo
                        {
                            let (tid, ttgt) = {
                                let t = stmt_target.borrow();
                                (t.instruction.id, t.instruction.target)
                            };
                            function.borrow_mut().remove_jump(tid, ttgt);
                            let (op, a, b, c, d) = {
                                let t = stmt_i.borrow();
                                (
                                    t.instruction.ty,
                                    t.instruction.a,
                                    t.instruction.b,
                                    t.instruction.c,
                                    t.instruction.d,
                                )
                            };
                            let mut st = stmt_target.borrow_mut();
                            st.ty = StatementType::Return;
                            st.instruction.ty = op;
                            st.instruction.a = a;
                            st.instruction.b = b;
                            st.instruction.c = c;
                            st.instruction.d = d;
                            drop(st);
                            stmt_i.borrow_mut().ty = StatementType::Empty;
                            merged = true;
                        }
                    }
                }
            }
            if merged {
                continue;
            }
            if stmt_i.borrow().instruction.ty == BC_OP::Ret0 {
                stmt_i.borrow_mut().ty = StatementType::Empty;
            }
            break;
        }

        if std::env::var("LJDEC_DEBUG_PARSE").is_ok() {
            eprintln!("[DBG] group_jumps end: block_len={}", block.len());
        }
        function.borrow_mut().block = block;
        self.build_loops(function);
    }

    /// Port of `build_loops`.
    fn build_loops(&mut self, function: &Rc<RefCell<Function>>) {
        let mut block: Vec<Option<usize>> = function.borrow().block.clone();

        let mut i = block.len();
        while i > 0 {
            i -= 1;
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            if stmt.borrow().ty != StatementType::Instruction {
                continue;
            }

            let instr_ty = stmt.borrow().instruction.ty;
            let instr_id = stmt.borrow().instruction.id;
            let instr_target = stmt.borrow().instruction.target;
            let instr_label = stmt.borrow().instruction.label;

            match instr_ty {
                BC_OP::IsNext | BC_OP::Jmp => {
                    // Port of the C++ `BC_OP_ISNEXT` / `BC_OP_JMP` case.
                    stmt.borrow_mut().ty = StatementType::GenericFor;
                    let target_index = self.get_block_index_from_id(&block, instr_target);
                    // C++ indexes `targetIndex + 2` unconditionally; the
                    // bounds check only guards against malformed input.
                    if target_index == INVALID_ID as usize || target_index + 2 >= block.len() {
                        continue;
                    }
                    let break_target = Self::get_extended_id_from_statement(
                        &self.statements[block[target_index + 2].unwrap()],
                    );

                    // C++: block[targetIndex]->instruction.target =
                    //         block[i]->instruction.label;
                    //       block[i]->instruction = block[targetIndex]->instruction;
                    let next_target = self.statements[block[target_index + 1].unwrap()]
                        .borrow()
                        .instruction
                        .target;
                    let next_id = self.statements[block[target_index + 1].unwrap()]
                        .borrow()
                        .instruction
                        .id;
                    let target_instr = {
                        let mut ts =
                            self.statements[block[target_index].unwrap()].borrow_mut();
                        ts.instruction.target = instr_label;
                        ts.instruction.clone()
                    };

                    // C++: id = block[targetIndex + 1]->target - 1;
                    //      label = block[i]->instruction.target;
                    //      target = block[targetIndex + 1]->id + 1;
                    {
                        let mut s = stmt.borrow_mut();
                        s.instruction = target_instr;
                        s.instruction.id = next_target.wrapping_sub(1);
                        s.instruction.label = s.instruction.target;
                        s.instruction.target = next_id + 1;
                    }

                    // C++: block[targetIndex]->type = AST_STATEMENT_EMPTY;
                    self.statements[block[target_index].unwrap()]
                        .borrow_mut()
                        .ty = StatementType::Empty;

                    // C++ inserts the range [i+1, targetIndex+1) into the
                    // inner block, then erases [i+1, targetIndex+2) from the
                    // top-level block. The trailing ITERL at targetIndex+1 is
                    // erased but never moved into the block, so it goes away.
                    let inner: Vec<Option<usize>> =
                        block.splice(i + 1..target_index + 1, Vec::new()).collect();
                    stmt.borrow_mut().block = inner;
                    // Discard the trailing ITERL: after the splice removed
                    // (target_index - i) elements ahead of it, the element
                    // originally at target_index + 1 now sits at index i + 1.
                    block.remove(i + 1);

                    // C++: add_loop(block[i]->instruction.id,
                    //          block[i]->instruction.target) — the values
                    // rewritten above.
                    let (new_id, new_target) = {
                        let s = stmt.borrow();
                        (s.instruction.id, s.instruction.target)
                    };
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .add_loop(new_id, new_target);

                    // build_break_statements(inner, breakTarget)
                    let inner_block = stmt.borrow().block.clone();
                    for inner_idx in inner_block.iter().flatten() {
                        let inner_stmt = &self.statements[*inner_idx];
                        if inner_stmt.borrow().ty == StatementType::Goto
                            && inner_stmt.borrow().instruction.target == break_target
                        {
                            inner_stmt.borrow_mut().ty = StatementType::Break;
                        }
                    }

                    // build_local_scopes(function, block[i]->block)
                    let mut inner_for_scopes = stmt.borrow().block.clone();
                    let fn_clone = Rc::clone(function);
                    self.build_local_scopes(&fn_clone, &mut inner_for_scopes);
                    stmt.borrow_mut().block = inner_for_scopes;
                }
                BC_OP::ForI => {
                    stmt.borrow_mut().ty = StatementType::NumericFor;
                    let target_index = self.get_block_index_from_id(&block, instr_target);
                    if target_index == INVALID_ID as usize || target_index == 0 {
                        continue;
                    }
                    let break_target =
                        Self::get_extended_id_from_statement(
                            &self.statements[block[target_index].unwrap()],
                        );
                    self.statements[block[target_index - 1].unwrap()]
                        .borrow_mut()
                        .ty = StatementType::Empty;
                    let inner: Vec<Option<usize>> =
                        block.splice(i + 1..target_index, Vec::new()).collect();
                    stmt.borrow_mut().block = inner;
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .add_loop(instr_id, instr_target);
                    let inner_block = stmt.borrow().block.clone();
                    for inner_idx in inner_block.iter().flatten() {
                        let inner_stmt = &self.statements[*inner_idx];
                        if inner_stmt.borrow().ty == StatementType::Goto
                            && inner_stmt.borrow().instruction.target == break_target
                        {
                            inner_stmt.borrow_mut().ty = StatementType::Break;
                        }
                    }
                    let mut inner_for_scopes =
                        self.statements[stmt_idx].borrow().block.clone();
                    let fn_clone = Rc::clone(function);
                    self.build_local_scopes(&fn_clone, &mut inner_for_scopes);
                    self.statements[stmt_idx].borrow_mut().block = inner_for_scopes;
                }
                BC_OP::Loop => {
                    crate::error::assert(
                        instr_target >= instr_id,
                        "LOOP instruction has invalid jump target",
                        self.bytecode.file_path.clone(),
                        crate::DEBUG_INFO!("build_loops"),
                    )
                    .ok();
                    function.borrow_mut().remove_jump(instr_id, instr_target);

                    if instr_target == instr_id {
                        crate::error::assert(
                            i + 1 < block.len()
                                && self.statements[block[i + 1].unwrap()].borrow().ty
                                    == StatementType::Goto
                                && self.statements[block[i + 1].unwrap()].borrow()
                                    .instruction
                                    .target
                                    <= instr_id
                                && !function
                                    .borrow()
                                    .is_valid_label(
                                        self.statements[block[i + 1].unwrap()].borrow()
                                            .instruction
                                            .label,
                                    ),
                            "Invalid goto loop",
                            self.bytecode.file_path.clone(),
                            crate::DEBUG_INFO!("build_loops"),
                        )
                        .ok();
                        let next_sidx = block[i + 1].unwrap();
                        stmt.borrow_mut().ty = StatementType::Empty;
                        // C++: block[i + 1]->instruction.type =
                        //      block[i]->instruction.type;
                        self.statements[next_sidx].borrow_mut().instruction.ty =
                            instr_ty;
                        continue;
                    }

                    stmt.borrow_mut().ty = StatementType::Loop;
                    let target_index = self.get_block_index_from_id(&block, instr_target);
                    if target_index == INVALID_ID as usize {
                        continue;
                    }
                    let break_target =
                        Self::get_extended_id_from_statement(
                            &self.statements[block[target_index].unwrap()],
                        );
                    let inner: Vec<Option<usize>> =
                        block.splice(i + 1..target_index, Vec::new()).collect();
                    stmt.borrow_mut().block = inner;
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .add_loop(instr_id, instr_target);

                    // build_break_statements(inner, breakTarget)
                    let inner_block = stmt.borrow().block.clone();
                    for inner_idx in inner_block.iter().flatten() {
                        let inner_stmt = &self.statements[*inner_idx];
                        if inner_stmt.borrow().ty == StatementType::Goto
                            && inner_stmt.borrow().instruction.target == break_target
                        {
                            inner_stmt.borrow_mut().ty = StatementType::Break;
                        }
                    }

                    // Port of the trailing-CONDITION break/goto insertion:
                    // when the loop body ends in a condition and the loop
                    // header label has jumps inside the body, append a
                    // `break` + back-`goto` pair so the condition can exit
                    // the loop.
                    let back_is_condition = stmt
                        .borrow()
                        .block
                        .last()
                        .and_then(|x| *x)
                        .map(|si| self.statements[si].borrow().ty)
                        == Some(StatementType::Condition);
                    let loop_label = stmt.borrow().instruction.label;
                    if back_is_condition
                        && function.borrow().is_valid_label(loop_label)
                        && break_target != instr_id
                    {
                        let jump_ids = function
                            .borrow()
                            .labels
                            .get(loop_label as usize)
                            .map(|l| l.jump_ids.clone())
                            .unwrap_or_default();
                        let mut inner = stmt.borrow().block.clone();
                        let mut j = jump_ids.len();
                        loop {
                            if j == 0 {
                                break;
                            }
                            j -= 1;
                            if jump_ids[j] <= instr_id {
                                break;
                            }
                            if jump_ids[j] >= instr_target {
                                continue;
                            }
                            let idx = self.get_block_index_from_id(&inner, jump_ids[j] - 1);
                            if idx != INVALID_ID as usize
                                && self.statements[inner[idx].unwrap()].borrow().ty
                                    == StatementType::Condition
                            {
                                let break_stmt = self.new_statement(StatementType::Break);
                                {
                                    let mut s = self.statements[break_stmt].borrow_mut();
                                    s.instruction.ty = BC_OP::Jmp;
                                    s.instruction.target = break_target;
                                }
                                let goto_stmt = self.new_statement(StatementType::Goto);
                                {
                                    let mut s = self.statements[goto_stmt].borrow_mut();
                                    s.instruction.ty = BC_OP::Jmp;
                                    s.instruction.target = instr_id;
                                }
                                inner.push(Some(break_stmt));
                                inner.push(Some(goto_stmt));
                            }
                            break;
                        }
                        stmt.borrow_mut().block = inner;
                    }

                    let mut inner_loop_scopes =
                        self.statements[stmt_idx].borrow().block.clone();
                    let fn_clone = Rc::clone(function);
                    self.build_local_scopes(&fn_clone, &mut inner_loop_scopes);
                    self.statements[stmt_idx].borrow_mut().block = inner_loop_scopes;
                }
                _ => {}
            }
        }

        if std::env::var("LJDEC_DEBUG_PARSE").is_ok() {
            eprintln!("[DBG] build_loops end (pre-local_scopes): block_len={}", block.len());
        }
        function.borrow_mut().block = block;
        let fn_clone = Rc::clone(function);
        let mut owned_block = fn_clone.borrow().block.clone();
        self.build_local_scopes(&fn_clone, &mut owned_block);
        if std::env::var("LJDEC_DEBUG_PARSE").is_ok() {
            eprintln!("[DBG] build_local_scopes end: block_len={}", owned_block.len());
        }
        fn_clone.borrow_mut().block = owned_block;
    }

    /// Port of `build_local_scopes`.
    fn build_local_scopes(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &mut Vec<Option<usize>>,
    ) {
        if !function.borrow().has_debug_info {
            let fn_clone = Rc::clone(function);
            self.build_expressions(&fn_clone, block);
            return;
        }

        let locals = function.borrow().locals.clone();
        let fn_clone = Rc::clone(function);
        let mut i = locals.len();
        while i > 0 {
            i -= 1;
            let local = &locals[i];
            let scope_begin_index = self.get_block_index_from_id(block, local.scope_begin);
            if scope_begin_index == INVALID_ID as usize {
                continue;
            }

            let sidx = block[scope_begin_index].unwrap();
            let stmt_ty = self.statements[sidx].borrow().ty;
            if stmt_ty == StatementType::NumericFor || stmt_ty == StatementType::GenericFor {
                self.statements[sidx]
                    .borrow_mut()
                    .locals = Some(i);
                continue;
            }

            let decl_idx = self.new_statement(StatementType::Declaration);
            self.statements[decl_idx].borrow_mut().locals = Some(i);
            block.insert(scope_begin_index + 1, Some(decl_idx));

            if local.scope_end > local.scope_begin {
                self.statements[decl_idx].borrow_mut().instruction.id = local.scope_begin + 1;
                let mut end = self.get_block_index_from_id(block, local.scope_end + 1);
                if end == INVALID_ID as usize {
                    end = block.len();
                }

                while end > 0 {
                    let prev_idx = block[end - 1].unwrap();
                    let prev_ty = self.statements[prev_idx].borrow().ty;
                    let prev_exclude = self.statements[prev_idx]
                        .borrow()
                        .locals
                        .and_then(|l| locals.get(l).map(|l| l.exclude_block))
                        .unwrap_or(false);
                    if prev_ty == StatementType::Declaration && prev_exclude {
                        end -= 1;
                    } else {
                        break;
                    }
                }

                let inner: Vec<Option<usize>> =
                    block.splice(scope_begin_index + 2..end, Vec::new()).collect();
                let mut inner_block = inner.clone();
                self.statements[decl_idx].borrow_mut().block = inner.clone();
                self.build_expressions(&fn_clone, &mut inner_block);
                self.statements[decl_idx].borrow_mut().block = inner_block;
            }
        }

        self.build_expressions(&fn_clone, block);
    }

    /// Port of `build_expressions`.
    fn build_expressions(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &mut Vec<Option<usize>>,
    ) {
        let mut i = block.len();
        while i > 0 {
            i -= 1;
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            let stmt_ty = stmt.borrow().ty;
            let instr_ty = stmt.borrow().instruction.ty;
            let instr_a = stmt.borrow().instruction.a;
            let instr_b = stmt.borrow().instruction.b;
            let instr_c = stmt.borrow().instruction.c;
            let instr_d = stmt.borrow().instruction.d;

            match stmt_ty {
                StatementType::Instruction => {
                    stmt.borrow_mut().ty = StatementType::Assignment;
                    stmt.borrow_mut().assignment.expressions = vec![None];

                    match instr_ty {
                        BC_OP::Mov => {
                            let expr = self.new_slot(instr_d as u8);
                            stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                            stmt.borrow_mut().assignment.open_slots.push(expr);
                        }
                        BC_OP::Not | BC_OP::Unm | BC_OP::Len => {
                            let expr = self.new_expression(ExpressionType::UnaryOperation);
                            {
                                let mut e = self.expressions[expr].borrow_mut();
                                if let ExpressionData::UnaryOperation(op) = &mut e.data {
                                    op.ty = match instr_ty {
                                        BC_OP::Not => UnaryOp::Not,
                                        BC_OP::Unm => UnaryOp::Minus,
                                        _ => UnaryOp::Length,
                                    };
                                }
                            }
                            if instr_ty == BC_OP::Not {
                                stmt.borrow_mut()
                                    .assignment
                                    .allowed_constant_type = ConstantType::Invalid;
                            } else if instr_ty == BC_OP::Unm {
                                stmt.borrow_mut()
                                    .assignment
                                    .allowed_constant_type = ConstantType::Bool;
                            }
                            let operand = self.new_slot(instr_d as u8);
                            {
                                let mut e = self.expressions[expr].borrow_mut();
                                if let ExpressionData::UnaryOperation(op) = &mut e.data {
                                    op.operand = Some(operand);
                                }
                            }
                            stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                            stmt.borrow_mut().assignment.open_slots.push(operand);
                        }
                        BC_OP::AddVn
                        | BC_OP::SubVn
                        | BC_OP::MulVn
                        | BC_OP::DivVn
                        | BC_OP::ModVn
                        | BC_OP::AddNv
                        | BC_OP::SubNv
                        | BC_OP::MulNv
                        | BC_OP::DivNv
                        | BC_OP::ModNv
                        | BC_OP::AddVv
                        | BC_OP::SubVv
                        | BC_OP::MulVv
                        | BC_OP::DivVv
                        | BC_OP::ModVv
                        | BC_OP::Pow
                        // C++ falls through from the arithmetic cases into
                        // `BC_OP_CAT`, so `Cat` also gets BOOL_CONSTANT here.
                        | BC_OP::Cat => {
                            stmt.borrow_mut()
                                .assignment
                                .allowed_constant_type = ConstantType::Bool;
                        }
                        _ => {}
                    }

                    match instr_ty {
                            BC_OP::AddVn
                            | BC_OP::SubVn
                            | BC_OP::MulVn
                            | BC_OP::DivVn
                            | BC_OP::ModVn
                            | BC_OP::AddNv
                            | BC_OP::SubNv
                            | BC_OP::MulNv
                            | BC_OP::DivNv
                            | BC_OP::ModNv
                            | BC_OP::AddVv
                            | BC_OP::SubVv
                            | BC_OP::MulVv
                            | BC_OP::DivVv
                            | BC_OP::ModVv
                            | BC_OP::Pow
                            | BC_OP::Cat => {
                                let expr = self.new_expression(ExpressionType::BinaryOperation);
                                {
                                    let mut e = self.expressions[expr].borrow_mut();
                                    if let ExpressionData::BinaryOperation(op) = &mut e.data {
                                        op.ty = match instr_ty {
                                            BC_OP::AddVn | BC_OP::AddNv | BC_OP::AddVv => {
                                                BinaryOp::Addition
                                            }
                                            BC_OP::SubVn | BC_OP::SubNv | BC_OP::SubVv => {
                                                BinaryOp::Subtraction
                                            }
                                            BC_OP::MulVn | BC_OP::MulNv | BC_OP::MulVv => {
                                                BinaryOp::Multiplication
                                            }
                                            BC_OP::DivVn | BC_OP::DivNv | BC_OP::DivVv => {
                                                BinaryOp::Division
                                            }
                                            BC_OP::ModVn | BC_OP::ModNv | BC_OP::ModVv => {
                                                BinaryOp::Modulo
                                            }
                                            BC_OP::Pow => BinaryOp::Exponentiation,
                                            BC_OP::Cat => BinaryOp::Concatenation,
                                            _ => BinaryOp::Addition,
                                        };
                                    }
                                }

                                match instr_ty {
                                    BC_OP::AddVn
                                    | BC_OP::SubVn
                                    | BC_OP::MulVn
                                    | BC_OP::DivVn
                                    | BC_OP::ModVn => {
                                        let left = self.new_slot(instr_b);
                                        let right = self.new_number(function, instr_c as u16);
                                        {
                                            let mut e = self.expressions[expr].borrow_mut();
                                            if let ExpressionData::BinaryOperation(op) =
                                                &mut e.data
                                            {
                                                op.left_operand = Some(left);
                                                op.right_operand = Some(right);
                                            }
                                        }
                                        stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                        stmt.borrow_mut().assignment.open_slots.push(left);
                                    }
                                    BC_OP::AddNv
                                    | BC_OP::SubNv
                                    | BC_OP::MulNv
                                    | BC_OP::DivNv
                                    | BC_OP::ModNv => {
                                        let left = self.new_number(function, instr_c as u16);
                                        let right = self.new_slot(instr_b);
                                        {
                                            let mut e = self.expressions[expr].borrow_mut();
                                            if let ExpressionData::BinaryOperation(op) =
                                                &mut e.data
                                            {
                                                op.left_operand = Some(left);
                                                op.right_operand = Some(right);
                                            }
                                        }
                                        stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                        stmt.borrow_mut().assignment.open_slots.push(right);
                                    }
                                    BC_OP::AddVv
                                    | BC_OP::SubVv
                                    | BC_OP::MulVv
                                    | BC_OP::DivVv
                                    | BC_OP::ModVv
                                    | BC_OP::Pow => {
                                        let left = self.new_slot(instr_b);
                                        let right = self.new_slot(instr_c);
                                        {
                                            let mut e = self.expressions[expr].borrow_mut();
                                            if let ExpressionData::BinaryOperation(op) =
                                                &mut e.data
                                            {
                                                op.left_operand = Some(left);
                                                op.right_operand = Some(right);
                                            }
                                        }
                                        stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                        stmt.borrow_mut().assignment.open_slots.push(left);
                                        stmt.borrow_mut().assignment.open_slots.push(right);
                                    }
                                    BC_OP::Cat => {
                                        let left = self.new_slot(instr_b);
                                        {
                                            let mut e = self.expressions[expr].borrow_mut();
                                            if let ExpressionData::BinaryOperation(op) =
                                                &mut e.data
                                            {
                                                op.left_operand = Some(left);
                                            }
                                        }

                                        let mut current = expr;
                                        loop {
                                            // C++ registers the current expression's
                                            // leftOperand at the top of every iteration
                                            // (ast.cpp BC_OP_CAT case).
                                            let left_operand =
                                                match &self.expressions[current].borrow().data {
                                                    ExpressionData::BinaryOperation(op) => {
                                                        op.left_operand
                                                    }
                                                    _ => None,
                                                };
                                            if let Some(l) = left_operand {
                                                stmt.borrow_mut()
                                                    .assignment
                                                    .open_slots
                                                    .push(l);
                                            }

                                            let left_slot = left_operand.map(|l| {
                                                self.expressions[l].borrow().data.clone()
                                            });
                                            let slot_val = match &left_slot {
                                                Some(ExpressionData::Variable(v)) => v.slot,
                                                _ => 0,
                                            };

                                            if slot_val == instr_c.wrapping_sub(1) {
                                                let right = self.new_slot(instr_c);
                                                {
                                                    let mut e =
                                                        self.expressions[current].borrow_mut();
                                                    if let ExpressionData::BinaryOperation(
                                                        op,
                                                    ) = &mut e.data
                                                    {
                                                        op.right_operand = Some(right);
                                                    }
                                                }
                                                stmt.borrow_mut().assignment.open_slots.push(right);
                                                break;
                                            }

                                            let next =
                                                self.new_expression(ExpressionType::BinaryOperation);
                                            let next_slot =
                                                self.new_slot(slot_val.wrapping_add(1));
                                            {
                                                let mut e = self.expressions[next].borrow_mut();
                                                if let ExpressionData::BinaryOperation(op) =
                                                    &mut e.data
                                                {
                                                    op.ty = BinaryOp::Concatenation;
                                                    op.left_operand = Some(next_slot);
                                                }
                                            }
                                            {
                                                let mut e =
                                                    self.expressions[current].borrow_mut();
                                                if let ExpressionData::BinaryOperation(op) =
                                                    &mut e.data
                                                {
                                                    op.right_operand = Some(next);
                                                }
                                            }
                                            current = next;
                                        }

                                        stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                    }
                                    _ => {}
                                }

                            }
                            BC_OP::KStr => {
                                let expr = self.new_string(function, instr_d);
                                Self::check_valid_name(
                                    &mut self.expressions[expr].borrow_mut().data,
                                );
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                            }
                            BC_OP::KCdata => {
                                let expr = self.new_cdata(function, instr_d);
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                            }
                            BC_OP::KShort => {
                                let expr = self.new_signed_literal(instr_d);
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                            }
                            BC_OP::KNum => {
                                let expr = self.new_number(function, instr_d);
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                            }
                            BC_OP::KPri => {
                                let expr = self.new_primitive(instr_d as u8);
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                            }
                            BC_OP::KNil => {
                                let expr = self.new_primitive(0);
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                if instr_a != instr_d as u8 {
                                    // Split a multi-slot nil into a range
                                    // statement (kept at `i - 1` after the
                                    // insert) and a single-slot statement for
                                    // the last slot (the original statement).
                                    // Mirrors the C++ `BC_OP_KNIL` case.
                                    let new_stmt = self.new_statement(StatementType::Instruction);
                                    {
                                        let mut ns = self.statements[new_stmt].borrow_mut();
                                        ns.instruction = stmt.borrow().instruction.clone();
                                        ns.instruction.d -= 1;
                                    }
                                    block.insert(i, Some(new_stmt));
                                    {
                                        let mut s = stmt.borrow_mut();
                                        s.instruction.a = s.instruction.d as u8;
                                        s.instruction.id = INVALID_ID;
                                        s.instruction.label = INVALID_ID;
                                    }
                                    i += 1;
                                    // The C++ fallback below would set
                                    // `variables = [Slot(a)]` using the
                                    // updated `a` (= original `d`).
                                    stmt.borrow_mut().assignment.variables = vec![Variable {
                                        ty: VariableType::Slot,
                                        slot: instr_d as u8,
                                        ..Default::default()
                                    }];
                                    continue;
                                }
                                // `a == d`: single slot; fall through to the
                                // default-variable fallback (C++ `break`).
                            }
                            BC_OP::Uget => {
                                let expr = self.new_expression(ExpressionType::Variable);
                                {
                                    let mut e = self.expressions[expr].borrow_mut();
                                    if let ExpressionData::Variable(v) = &mut e.data {
                                        v.ty = VariableType::Upvalue;
                                        v.slot_scope = function
                                            .borrow()
                                            .upvalues
                                            .get(instr_d as usize)
                                            .and_then(|u| u.slot_scope.clone());
                                    }
                                }
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                            }
                            BC_OP::UsetV | BC_OP::UsetS | BC_OP::UsetN | BC_OP::UsetP => {
                                stmt.borrow_mut().assignment.variables = vec![Variable {
                                    ty: VariableType::Upvalue,
                                    slot: instr_a,
                                    slot_scope: function
                                        .borrow()
                                        .upvalues
                                        .get(instr_a as usize)
                                        .and_then(|u| u.slot_scope.clone()),
                                    ..Default::default()
                                }];
                                match instr_ty {
                                    BC_OP::UsetV => {
                                        let expr = self.new_slot(instr_d as u8);
                                        stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                        stmt.borrow_mut().assignment.open_slots.push(expr);
                                    }
                                    BC_OP::UsetS => {
                                        let expr = self.new_string(function, instr_d);
                                        stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                    }
                                    BC_OP::UsetN => {
                                        let expr = self.new_number(function, instr_d);
                                        stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                    }
                                    BC_OP::UsetP => {
                                        let expr = self.new_primitive(instr_d as u8);
                                        stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                    }
                                    _ => {}
                                }
                                continue;
                            }
                            BC_OP::FNew => {
                                let expr = self.new_expression(ExpressionType::Function);
                                {
                                    let mut e = self.expressions[expr].borrow_mut();
                                    if let ExpressionData::Function(f) = &mut e.data {
                                        *f = stmt.borrow().function;
                                    }
                                }
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                            }
                            BC_OP::TNew => {
                                let expr = self.new_expression(ExpressionType::Table);
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                stmt.borrow_mut().assignment.is_table_constructor = true;
                            }
                            BC_OP::TDup => {
                                let expr = self.new_table(function, instr_d);
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                stmt.borrow_mut().assignment.is_table_constructor = true;
                            }
                            BC_OP::GGet => {
                                let expr = self.new_expression(ExpressionType::Variable);
                                let name = function.borrow().get_constant(instr_d).string.clone();
                                {
                                    let mut e = self.expressions[expr].borrow_mut();
                                    if let ExpressionData::Variable(v) = &mut e.data {
                                        v.ty = VariableType::Global;
                                        v.name = name;
                                    }
                                }
                                if function.borrow().has_debug_info {
                                    let name = function.borrow().get_constant(instr_d).string.clone();
                                    function.borrow_mut().used_globals.push(name);
                                }
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                            }
                            BC_OP::GSet => {
                                let name = function
                                    .borrow()
                                    .get_constant(instr_d)
                                    .string
                                    .clone();
                                stmt.borrow_mut().assignment.variables = vec![Variable {
                                    ty: VariableType::Global,
                                    name: name.clone(),
                                    ..Default::default()
                                }];
                                if function.borrow().has_debug_info {
                                    function.borrow_mut().used_globals.push(name);
                                }
                                let expr = self.new_slot(instr_a);
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                stmt.borrow_mut().assignment.open_slots.push(expr);
                                continue;
                            }
                            BC_OP::TGetV | BC_OP::TGetS | BC_OP::TGetB => {
                                let expr = self.new_expression(ExpressionType::Variable);
                                let table = self.new_slot(instr_b);
                                let mut table_index = None;
                                match instr_ty {
                                    BC_OP::TGetV => {
                                        table_index = Some(self.new_slot(instr_c));
                                    }
                                    BC_OP::TGetS => {
                                        let ti = self.new_string(function, instr_c as u16);
                                        Self::check_valid_name(
                                            &mut self.expressions[ti].borrow_mut().data,
                                        );
                                        table_index = Some(ti);
                                    }
                                    BC_OP::TGetB => {
                                        table_index = Some(self.new_literal(instr_c));
                                    }
                                    _ => {}
                                }
                                {
                                    let mut e = self.expressions[expr].borrow_mut();
                                    if let ExpressionData::Variable(v) = &mut e.data {
                                        v.ty = VariableType::TableIndex;
                                        v.table = Some(table);
                                        v.table_index = table_index;
                                    }
                                }
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                stmt.borrow_mut().assignment.open_slots.push(table);
                                if instr_ty == BC_OP::TGetV {
                                    stmt.borrow_mut()
                                        .assignment
                                        .open_slots
                                        .push(table_index.unwrap());
                                }
                            }
                            BC_OP::TSetV | BC_OP::TSetS | BC_OP::TSetB => {
                                let mut table_index = None;
                                match instr_ty {
                                    BC_OP::TSetV => {
                                        table_index = Some(self.new_slot(instr_c));
                                    }
                                    BC_OP::TSetS => {
                                        let ti = self.new_string(function, instr_c as u16);
                                        Self::check_valid_name(
                                            &mut self.expressions[ti].borrow_mut().data,
                                        );
                                        table_index = Some(ti);
                                    }
                                    BC_OP::TSetB => {
                                        table_index = Some(self.new_literal(instr_c));
                                    }
                                    _ => {}
                                }
                                let table = self.new_slot(instr_b);
                                stmt.borrow_mut().assignment.variables = vec![Variable {
                                    ty: VariableType::TableIndex,
                                    table: Some(table),
                                    table_index,
                                    ..Default::default()
                                }];
                                if instr_ty == BC_OP::TSetV {
                                    stmt.borrow_mut()
                                        .assignment
                                        .open_slots
                                        .push(table_index.unwrap());
                                }
                                let expr = self.new_slot(instr_a);
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                stmt.borrow_mut().assignment.open_slots.push(expr);
                                continue;
                            }
                            BC_OP::TSetM => {
                                let num_const =
                                    function.borrow().get_number_constant(instr_d).clone();
                                stmt.borrow_mut().assignment.variables = vec![Variable {
                                    ty: VariableType::TableIndex,
                                    is_multres: true,
                                    table: Some(self.new_slot(instr_a.wrapping_sub(1))),
                                    multres_index: f64::from_bits(num_const.number) as u32,
                                    ..Default::default()
                                }];
                                let expr = self.new_slot(instr_a);
                                {
                                    let mut e = self.expressions[expr].borrow_mut();
                                    if let ExpressionData::Variable(v) = &mut e.data {
                                        v.is_multres = true;
                                    }
                                }
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                stmt.borrow_mut().assignment.open_slots.push(expr);
                                continue;
                            }
                            BC_OP::CallM | BC_OP::Call => {
                                let expr = self.new_expression(ExpressionType::FunctionCall);
                                if instr_b != 0 {
                                    if instr_b == 1 {
                                        stmt.borrow_mut().ty = StatementType::FunctionCall;
                                    } else {
                                        let vars: Vec<Variable> = (0..(instr_b - 1))
                                            .map(|j| Variable {
                                                ty: VariableType::Slot,
                                                slot: instr_a + j as u8,
                                                ..Default::default()
                                            })
                                            .collect();
                                        stmt.borrow_mut().assignment.variables = vars.clone();
                                        let mut e = self.expressions[expr].borrow_mut();
                                        if let ExpressionData::FunctionCall(fc) = &mut e.data {
                                            fc.return_count = vars.len() as u8;
                                        }
                                    }
                                } else {
                                    stmt.borrow_mut().assignment.variables = vec![Variable {
                                        ty: VariableType::Slot,
                                        slot: instr_a,
                                        is_multres: true,
                                        ..Default::default()
                                    }];
                                }
                                let func_slot = self.new_slot(instr_a);
                                let arg_count =
                                    instr_c.wrapping_sub(if instr_ty == BC_OP::Call {
                                        1
                                    } else {
                                        0
                                    }) as usize;
                                let mut args: Vec<Option<usize>> = Vec::with_capacity(arg_count);
                                let offset = if self.is_fr2_enabled { 2 } else { 1 };
                                for j in 0..arg_count {
                                    args.push(Some(self.new_slot(instr_a + offset + j as u8)));
                                }
                                {
                                    let mut e = self.expressions[expr].borrow_mut();
                                    if let ExpressionData::FunctionCall(fc) = &mut e.data {
                                        fc.function = Some(func_slot);
                                        fc.arguments = args.clone();
                                    }
                                }
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                stmt.borrow_mut().assignment.open_slots.push(func_slot);
                                for a in &args {
                                    if let Some(a) = a {
                                        stmt.borrow_mut().assignment.open_slots.push(*a);
                                    }
                                }
                                if !args.is_empty() {
                                    stmt.borrow_mut().assignment.is_potential_method = true;
                                }
                                if instr_ty == BC_OP::CallM {
                                    let mr = self.new_slot(instr_a + offset + instr_c);
                                    {
                                        let mut e = self.expressions[mr].borrow_mut();
                                        if let ExpressionData::Variable(v) = &mut e.data {
                                            v.is_multres = true;
                                        }
                                    }
                                    let mut e = self.expressions[expr].borrow_mut();
                                    if let ExpressionData::FunctionCall(fc) = &mut e.data {
                                        fc.multres_argument = Some(mr);
                                    }
                                    stmt.borrow_mut().assignment.open_slots.push(mr);
                                }
                                continue;
                            }
                            BC_OP::Varg => {
                                let expr = self.new_expression(ExpressionType::Vararg);
                                if instr_b != 0 {
                                    if instr_b == 1 {
                                        stmt.borrow_mut().ty = StatementType::FunctionCall;
                                    } else {
                                        let vars: Vec<Variable> = (0..(instr_b - 1))
                                            .map(|j| Variable {
                                                ty: VariableType::Slot,
                                                slot: instr_a + j as u8,
                                                ..Default::default()
                                            })
                                            .collect();
                                        stmt.borrow_mut().assignment.variables = vars.clone();
                                        let mut e = self.expressions[expr].borrow_mut();
                                        if let ExpressionData::Vararg {
                                            ref mut return_count,
                                        } = e.data
                                        {
                                            *return_count = vars.len() as u8;
                                        }
                                    }
                                } else {
                                    stmt.borrow_mut().assignment.variables = vec![Variable {
                                        ty: VariableType::Slot,
                                        slot: instr_a,
                                        is_multres: true,
                                        ..Default::default()
                                    }];
                                }
                                stmt.borrow_mut().assignment.expressions[0] = Some(expr);
                                continue;
                            }
                            _ => {}
                        }

                        // Default: single slot variable
                        stmt.borrow_mut().assignment.variables = vec![Variable {
                            ty: VariableType::Slot,
                            slot: instr_a,
                            ..Default::default()
                        }];
                    }

                    StatementType::Return => {
                        if i > 0 {
                            let prev_idx = block[i - 1].unwrap();
                            let prev = &self.statements[prev_idx];
                            if prev.borrow().ty == StatementType::Empty
                                && prev.borrow().instruction.ty == BC_OP::UcLo
                                && !function
                                    .borrow()
                                    .is_valid_label(stmt.borrow().instruction.label)
                            {
                                stmt.borrow_mut().instruction.id = prev.borrow().instruction.id;
                                stmt.borrow_mut().instruction.label =
                                    prev.borrow().instruction.label;
                                i -= 1;
                                block.remove(i);
                            }
                        }

                        let instr_ty = stmt.borrow().instruction.ty;
                        let instr_a = stmt.borrow().instruction.a;
                        let instr_d = stmt.borrow().instruction.d;

                        match instr_ty {
                            BC_OP::CallMt | BC_OP::CallT => {
                                let expr = self.new_expression(ExpressionType::FunctionCall);
                                let func_slot = self.new_slot(instr_a);
                                let arg_count = instr_d.wrapping_sub(if instr_ty == BC_OP::CallT {
                                    1
                                } else {
                                    0
                                }) as usize;
                                let offset = if self.is_fr2_enabled { 2u16 } else { 1u16 };
                                let mut args: Vec<Option<usize>> = Vec::with_capacity(arg_count);
                                for j in 0..arg_count {
                                    args.push(Some(
                                        self.new_slot((instr_a as u16 + offset + j as u16) as u8),
                                    ));
                                }
                                {
                                    let mut e = self.expressions[expr].borrow_mut();
                                    if let ExpressionData::FunctionCall(fc) = &mut e.data {
                                        fc.function = Some(func_slot);
                                        fc.arguments = args.clone();
                                    }
                                }
                                stmt.borrow_mut().assignment.multres_return = Some(expr);
                                stmt.borrow_mut().assignment.open_slots.push(func_slot);
                                for a in &args {
                                    if let Some(a) = a {
                                        stmt.borrow_mut().assignment.open_slots.push(*a);
                                    }
                                }
                                if !args.is_empty() {
                                    stmt.borrow_mut().assignment.is_potential_method = true;
                                }
                                if instr_ty == BC_OP::CallMt {
                                    let mr =
                                        self.new_slot((instr_a as u16 + offset + instr_d) as u8);
                                    {
                                        let mut e = self.expressions[mr].borrow_mut();
                                        if let ExpressionData::Variable(v) = &mut e.data {
                                            v.is_multres = true;
                                        }
                                    }
                                    let mut e = self.expressions[expr].borrow_mut();
                                    if let ExpressionData::FunctionCall(fc) = &mut e.data {
                                        fc.multres_argument = Some(mr);
                                    }
                                    stmt.borrow_mut().assignment.open_slots.push(mr);
                                }
                            }
                            BC_OP::RetM | BC_OP::Ret | BC_OP::Ret1 => {
                                let count = if instr_ty == BC_OP::Ret1 {
                                    1
                                } else {
                                    (instr_d.wrapping_sub(if instr_ty == BC_OP::Ret {
                                        1
                                    } else {
                                        0
                                    })) as usize
                                };
                                let mut exprs: Vec<Option<usize>> = Vec::with_capacity(count);
                                let mut slots: Vec<usize> = Vec::with_capacity(count);
                                for j in 0..count {
                                    let e = self.new_slot(instr_a + j as u8);
                                    exprs.push(Some(e));
                                    slots.push(e);
                                }
                                stmt.borrow_mut().assignment.expressions = exprs;
                                stmt.borrow_mut().assignment.open_slots = slots;
                                if instr_ty == BC_OP::RetM {
                                    let mr = self.new_slot(instr_a + instr_d as u8);
                                    {
                                        let mut e = self.expressions[mr].borrow_mut();
                                        if let ExpressionData::Variable(v) = &mut e.data {
                                            v.is_multres = true;
                                        }
                                    }
                                    stmt.borrow_mut().assignment.multres_return = Some(mr);
                                    stmt.borrow_mut().assignment.open_slots.push(mr);
                                }
                            }
                            _ => {}
                        }
                    }

                    StatementType::Condition => {
                        let instr_ty = stmt.borrow().instruction.ty;
                        let instr_a = stmt.borrow().instruction.a;
                        let instr_d = stmt.borrow().instruction.d;

                        match instr_ty {
                            BC_OP::IsLt
                            | BC_OP::IsGe
                            | BC_OP::IsLe
                            | BC_OP::IsGt
                            | BC_OP::IsEqV
                            | BC_OP::IsNeV
                            | BC_OP::IsEqS
                            | BC_OP::IsNeS
                            | BC_OP::IsEqN
                            | BC_OP::IsNeN
                            | BC_OP::IsEqP
                            | BC_OP::IsNeP => {
                                let expr0 = self.new_slot(instr_a);
                                let expr1 = match instr_ty {
                                    BC_OP::IsLt
                                    | BC_OP::IsGe
                                    | BC_OP::IsLe
                                    | BC_OP::IsGt
                                    | BC_OP::IsEqV
                                    | BC_OP::IsNeV => {
                                        // C++ sets allowSlotSwap only for the ordered
                                        // comparisons (ISLT/ISGE/ISLE/ISGT); ISQEV/ISNEV
                                        // fall through to the same new_slot(d) body but
                                        // leave allowSlotSwap false, so equality
                                        // comparisons are never operand-swapped.
                                        if matches!(
                                            instr_ty,
                                            BC_OP::IsLt
                                                | BC_OP::IsGe
                                                | BC_OP::IsLe
                                                | BC_OP::IsGt
                                        ) {
                                            stmt.borrow_mut()
                                                .condition
                                                .allow_slot_swap = true;
                                        }
                                        self.new_slot(instr_d as u8)
                                    }
                                    BC_OP::IsEqS | BC_OP::IsNeS => {
                                        self.new_string(function, instr_d)
                                    }
                                    BC_OP::IsEqN | BC_OP::IsNeN => {
                                        self.new_number(function, instr_d)
                                    }
                                    BC_OP::IsEqP | BC_OP::IsNeP => {
                                        self.new_primitive(instr_d as u8)
                                    }
                                    _ => unreachable!(),
                                };
                                stmt.borrow_mut().assignment.expressions =
                                    vec![Some(expr0), Some(expr1)];
                                stmt.borrow_mut().assignment.open_slots.push(expr0);
                                if !matches!(
                                    instr_ty,
                                    BC_OP::IsEqS
                                        | BC_OP::IsNeS
                                        | BC_OP::IsEqN
                                        | BC_OP::IsNeN
                                        | BC_OP::IsEqP
                                        | BC_OP::IsNeP
                                ) {
                                    stmt.borrow_mut().assignment.open_slots.push(expr1);
                                }
                            }
                            BC_OP::IsTc | BC_OP::IsFc => {
                                stmt.borrow_mut().assignment.variables = vec![Variable {
                                    ty: VariableType::Slot,
                                    slot: instr_a,
                                    ..Default::default()
                                }];
                            }
                            _ => {}
                        }

                        if matches!(
                            instr_ty,
                            BC_OP::IsTc | BC_OP::IsFc | BC_OP::IsT | BC_OP::IsF
                        ) {
                            let expr = self.new_slot(instr_d as u8);
                            stmt.borrow_mut().assignment.expressions = vec![Some(expr)];
                            stmt.borrow_mut().assignment.open_slots.push(expr);
                            stmt.borrow_mut()
                                .assignment
                                .allowed_constant_type = ConstantType::Invalid;
                        }
                    }

                    StatementType::NumericFor => {
                        stmt.borrow_mut().assignment.variables = vec![Variable {
                            ty: VariableType::Slot,
                            slot: instr_a.wrapping_add(3),
                            ..Default::default()
                        }];
                        let e0 = self.new_slot(instr_a);
                        let e1 = self.new_slot(instr_a.wrapping_add(1));
                        let e2 = self.new_slot(instr_a.wrapping_add(2));
                        stmt.borrow_mut().assignment.expressions =
                            vec![Some(e0), Some(e1), Some(e2)];
                        stmt.borrow_mut().assignment.open_slots = vec![e0, e1, e2];
                    }

                    StatementType::GenericFor => {
                        let var_count = instr_b.wrapping_sub(1) as usize;
                        let vars: Vec<Variable> = (0..var_count)
                            .map(|j| Variable {
                                ty: VariableType::Slot,
                                slot: instr_a + j as u8,
                                ..Default::default()
                            })
                            .collect();
                        stmt.borrow_mut().assignment.variables = vars;
                        let e0 = self.new_slot(instr_a.wrapping_sub(3));
                        let e1 = self.new_slot(instr_a.wrapping_sub(2));
                        let e2 = self.new_slot(instr_a.wrapping_sub(1));
                        stmt.borrow_mut().assignment.expressions =
                            vec![Some(e0), Some(e1), Some(e2)];
                        stmt.borrow_mut().assignment.open_slots = vec![e0, e1, e2];
                    }

                    StatementType::Declaration => {
                        let locals = stmt.borrow().locals;
                        if let Some(li) = locals {
                            let local = function.borrow().locals[li].clone();
                            let mut vars: Vec<Variable> =
                                Vec::with_capacity(local.names.len());
                            let mut exprs: Vec<Option<usize>> =
                                Vec::with_capacity(local.names.len());
                            let mut slots: Vec<usize> = Vec::with_capacity(local.names.len());
                            for j in 0..local.names.len() {
                                let slot = local.base_slot + j as u8;
                                vars.push(Variable {
                                    ty: VariableType::Slot,
                                    slot,
                                    ..Default::default()
                                });
                                let e = self.new_slot(slot);
                                exprs.push(Some(e));
                                slots.push(e);
                            }
                            stmt.borrow_mut().assignment.variables = vars;
                            stmt.borrow_mut().assignment.expressions = exprs;
                            stmt.borrow_mut().assignment.open_slots = slots;
                        }
                    }

                    _ => {}
            }
        }
    }

    // --- helper functions ---
    /// Port of `get_block_index_from_id`.
    pub(crate) fn get_block_index_from_id(&self, block: &[Option<usize>], id: u32) -> usize {
        let mut i = block.len();
        while i > 0 {
            i -= 1;
            let sid = self.statements[block[i].unwrap()].borrow().instruction.id;
            if sid == INVALID_ID || sid >= id {
                if sid == id {
                    return i;
                }
            } else {
                break;
            }
        }
        INVALID_ID as usize
    }

    /// Port of `get_extended_id_from_statement`.
    fn get_extended_id_from_statement(stmt: &Rc<RefCell<Statement>>) -> u32 {
        match stmt.borrow().ty {
            StatementType::Goto | StatementType::Break => {
                if stmt.borrow().instruction.ty == BC_OP::Jmp {
                    return stmt.borrow().instruction.target;
                }
            }
            _ => {}
        }
        stmt.borrow().instruction.id
    }

    /// Port of `get_label_from_next_statement`.
    pub(crate) fn get_label_from_next_statement(
        &self,
        function: &Rc<RefCell<Function>>,
        block_info: &BlockInfo,
        return_extended: bool,
        exclude_declaration: bool,
    ) -> u32 {
        let block = block_info.block;
        let index = block_info.index;
        if index == block.len() - 1 {
            return match block_info.previous {
                Some(pb) => self.get_label_from_next_statement(
                    function, pb, return_extended, false,
                ),
                None => INVALID_ID,
            };
        }

        let mut stmt_idx = block[index + 1].unwrap();

        if exclude_declaration
            && self.statements[stmt_idx].borrow().ty == StatementType::Declaration
        {
            let has_block = !self.statements[stmt_idx].borrow().block.is_empty();
            if has_block {
                stmt_idx = self.statements[stmt_idx].borrow().block[0].unwrap();
            } else if index + 2 != block.len() {
                stmt_idx = block[index + 2].unwrap();
            } else {
                return match block_info.previous {
                    Some(pb) => self.get_label_from_next_statement(
                        function, pb, return_extended, false,
                    ),
                    None => INVALID_ID,
                };
            }
        }

        let stmt = Rc::clone(&self.statements[stmt_idx]);
        let stmt_ty = stmt.borrow().ty;
        let instr_ty = stmt.borrow().instruction.ty;
        let instr_target = stmt.borrow().instruction.target;
        let instr_label = stmt.borrow().instruction.label;

        match stmt_ty {
            StatementType::Empty | StatementType::Goto | StatementType::Break => {
                if return_extended && instr_ty == BC_OP::Jmp {
                    return function.borrow().get_label_from_id(instr_target);
                }
            }
            _ => {}
        }
        instr_label
    }

    /// Port of `is_valid_block`.
    fn is_valid_block(
        &self,
        function: &Rc<RefCell<Function>>,
        block_info: &BlockInfo,
        block_begin: u32,
    ) -> bool {
        let block = block_info.block;
        let index = block_info.index;
        if index == block.len() - 1 {
            return match block_info.previous {
                Some(pb) => self.is_valid_block(function, pb, block_begin),
                None => true,
            };
        }
        let next = block[index + 1].unwrap();
        let next_label = self.statements[next].borrow().instruction.label;
        let next_id = self.statements[next].borrow().instruction.id;
        let block_end = if next_label != INVALID_ID {
            function.borrow().labels[next_label as usize].target
        } else {
            next_id
        };
        if block_end == INVALID_ID {
            true
        } else if block_end > block_begin {
            function
                .borrow()
                .is_valid_block_range(block_begin, block_end - 1, false)
        } else {
            true
        }
    }

    /// Temporary audit: dump Slot/Upvalue variables that still lack a slot
    /// scope after the build (mirrors nothing in C++; dev-only).
    pub fn debug_missing_scopes(&self) {
        let mut unnamed = 0usize;
        for (ei, e) in self.expressions.iter().enumerate() {
            let e = e.borrow();
            if let ExpressionData::Variable(v) = &e.data {
                if matches!(v.ty, VariableType::Slot | VariableType::Upvalue)
                    && v.slot_scope.is_none()
                {
                    eprintln!("MISSING SCOPE: expr#{} ty={:?} slot={}", ei, v.ty, v.slot);
                }
                if let Some(r) = &v.slot_scope {
                    let owner = self.functions.get(r.owner);
                    let name = owner.map(|f| {
                        let f = f.borrow();
                        let resolved = f.slot_scope_collector.resolve(r);
                        f.slot_scope_collector
                            .scopes
                            .get(resolved.scope)
                            .map(|s| s.borrow().name.clone())
                            .unwrap_or_default()
                    });
                    if name.as_deref() == Some("") {
                        unnamed += 1;
                        if unnamed <= 20 {
                            eprintln!("UNNAMED SCOPE: expr#{} slot={} scope_name_empty", ei, v.slot);
                        }
                    }
                }
            }
        }
        eprintln!("TOTAL UNNAMED (expr arena): {}", unnamed);
        for (si, s) in self.statements.iter().enumerate() {
            let s = s.borrow();
            for v in s.assignment.variables.iter() {
                if matches!(v.ty, VariableType::Slot | VariableType::Upvalue)
                    && v.slot_scope.is_none()
                {
                    eprintln!(
                        "MISSING SCOPE: stmt#{} stmt_ty={:?} opcode={:?} var_ty={:?} slot={}",
                        si, s.ty, s.instruction.ty, v.ty, v.slot
                    );
                }
            }
            if std::env::var("LJDEC_DEBUG_STMTS").is_ok() && si < 60 {
                eprintln!(
                    "STMT#{} ty={:?} opcode={:?} id={} target={} exprs={:?} open_slots={:?} vars={:?}",
                    si,
                    s.ty,
                    s.instruction.ty,
                    s.instruction.id,
                    s.instruction.target,
                    s.assignment.expressions,
                    s.assignment.open_slots,
                    s.assignment
                        .variables
                        .iter()
                        .map(|v| (v.ty, v.slot))
                        .collect::<Vec<_>>()
                );
            }
        }
        for (fi, f) in self.functions.iter().enumerate() {
            let f = f.borrow();
            for (ui, uv) in f.upvalues.iter().enumerate() {
                if uv.slot_scope.is_none() {
                    eprintln!("MISSING SCOPE: fn#{} upvalue#{} slot={}", fi, ui, uv.slot);
                }
            }
        }
    }

    /// Dev-only: scan every function's statement tree for assignment
    /// statements that contain a null expression (the C++ writer would
    /// dereference those and crash).
    pub fn debug_null_exprs(&self) {
        fn walk(
            ast: &Ast,
            func_idx: usize,
            block: &[Option<usize>],
            depth: usize,
            out: &mut Vec<String>,
        ) {
            if depth > 64 {
                return;
            }
            for s in block.iter() {
                let Some(si) = s else { continue };
                let st = ast.statements[*si].borrow();
                if st.assignment.expressions.iter().any(|e| e.is_none()) {
                    let nulls_at: Vec<usize> = st
                        .assignment
                        .expressions
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| e.is_none())
                        .map(|(idx, _)| idx)
                        .collect();
                    out.push(format!(
                        "fn#{} depth={} stmt#{} ty={:?} op={:?} id={} tgt={} a={} b={} c={} d={} locals={:?} nexprs={} nulls_at={:?} vars={:?}",
                        func_idx,
                        depth,
                        *si,
                        st.ty,
                        st.instruction.ty,
                        st.instruction.id,
                        st.instruction.target,
                        st.instruction.a,
                        st.instruction.b,
                        st.instruction.c,
                        st.instruction.d,
                        st.locals,
                        st.assignment.expressions.len(),
                        nulls_at,
                        st.assignment
                            .variables
                            .iter()
                            .map(|v| (v.ty, v.slot))
                            .collect::<Vec<_>>()
                    ));
                }
                if !st.block.is_empty() {
                    walk(ast, func_idx, &st.block, depth + 1, out);
                }
            }
        }

        let mut out = Vec::new();
        for (fi, f) in self.functions.iter().enumerate() {
            let block = f.borrow().block.clone();
            walk(self, fi, &block, 0, &mut out);
        }
        for line in out.iter().take(30) {
            eprintln!("NULL-EXPR: {}", line);
        }
        eprintln!("TOTAL NULL-EXPR STMTS: {}", out.len());
    }

    /// Port of `build_slot_scopes`.
    fn build_slot_scopes(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &mut Vec<Option<usize>>,
        previous_block: Option<&BlockInfo>,
    ) {
        let mut i = block.len();
        while i > 0 {
            i -= 1;
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            let stmt_ty = stmt.borrow().ty;
            let instr_id = stmt.borrow().instruction.id;
            let instr_target = stmt.borrow().instruction.target;

            match stmt_ty {
                StatementType::NumericFor | StatementType::GenericFor => {
                    let vars = stmt.borrow().assignment.variables.clone();
                    for v in &vars {
                        // C++ asserts no active scope for the loop variable
                        // ("Slot scope does not match with for loop variable");
                        // validation-only, skipped.
                        function
                            .borrow_mut()
                            .slot_scope_collector
                            .begin_scope(v.slot, instr_target.wrapping_sub(1));
                    }
                    // C++ falls through to the LOOP case body.
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .extend_scopes(instr_id);
                    let mut inner = stmt.borrow().block.clone();
                    {
                        let fn_clone = Rc::clone(function);
                        self.build_slot_scopes(&fn_clone, &mut inner, None);
                    }
                    stmt.borrow_mut().block = inner;
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .merge_scopes(instr_target.wrapping_sub(1));
                }
                StatementType::Loop => {
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .extend_scopes(instr_id);
                    let mut inner = stmt.borrow().block.clone();
                    {
                        let fn_clone = Rc::clone(function);
                        let info = BlockInfo::new(block.as_slice(), i, previous_block);
                        self.build_slot_scopes(&fn_clone, &mut inner, Some(&info));
                    }
                    stmt.borrow_mut().block = inner;
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .merge_scopes(instr_target.wrapping_sub(1));
                }
                StatementType::Declaration => {
                    stmt.borrow_mut().instruction.id = INVALID_ID;
                    let local = stmt
                        .borrow()
                        .locals
                        .map(|l| function.borrow().locals[l].clone())
                        .unwrap_or_default();

                    let frame_size = function
                        .borrow()
                        .slot_scope_collector
                        .slot_infos
                        .len();
                    let mut j = frame_size;
                    while j > 0 {
                        j -= 1;
                        if (j as u8) < local.base_slot {
                            continue;
                        }
                        if function
                            .borrow()
                            .slot_scope_collector
                            .slot_infos[j]
                            .active_slot_scope
                            .is_none()
                        {
                            continue;
                        }

                        let mut k = j;
                        loop {
                            let nil_stmt = self.new_statement(StatementType::Assignment);
                            let nil_expr = self.new_primitive(0);
                            self.statements[nil_stmt].borrow_mut().assignment.expressions =
                                vec![Some(nil_expr)];
                            self.statements[nil_stmt].borrow_mut().assignment.variables =
                                vec![Variable {
                                    ty: VariableType::Slot,
                                    slot: k as u8,
                                    ..Default::default()
                                }];
                            block.insert(i + 1, Some(nil_stmt));

                            let mut ref_ = SlotScopeRef::default();
                            function
                                .borrow_mut()
                                .slot_scope_collector
                                .close_scope(k as u8, &mut ref_, local.scope_end);
                            self.statements[nil_stmt]
                                .borrow_mut()
                                .assignment
                                .variables[0]
                                .slot_scope = Some(ref_);

                            if k as u8 == local.base_slot {
                                break;
                            }
                            k = k.wrapping_sub(1);
                        }
                        break;
                    }

                    let vars = stmt.borrow().assignment.variables.clone();
                    for v in &vars {
                        function
                            .borrow_mut()
                            .slot_scope_collector
                            .begin_scope(v.slot, local.scope_end);
                    }

                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .extend_scopes(local.scope_begin);

                    let mut inner_block = self.statements[stmt_idx].borrow().block.clone();
                    {
                        let fn_clone = Rc::clone(function);
                        let info = BlockInfo::new(block.as_slice(), i, previous_block);
                        self.build_slot_scopes(&fn_clone, &mut inner_block, Some(&info));
                    }
                    self.statements[stmt_idx].borrow_mut().block = inner_block;

                    let frame_size = function
                        .borrow()
                        .slot_scope_collector
                        .slot_infos
                        .len();
                    let last_var_slot =
                        vars.last().map(|v| v.slot).unwrap_or(0);
                    let mut j = frame_size;
                    while j > 0 {
                        j -= 1;
                        if (j as u8) < last_var_slot + 1 {
                            continue;
                        }
                        if function
                            .borrow()
                            .slot_scope_collector
                            .slot_infos[j]
                            .active_slot_scope
                            .is_none()
                        {
                            continue;
                        }

                        let mut k = j;
                        loop {
                            let nil_stmt = self.new_statement(StatementType::Assignment);
                            let nil_expr = self.new_primitive(0);
                            self.statements[nil_stmt].borrow_mut().assignment.expressions =
                                vec![Some(nil_expr)];
                            self.statements[nil_stmt].borrow_mut().assignment.variables =
                                vec![Variable {
                                    ty: VariableType::Slot,
                                    slot: k as u8,
                                    ..Default::default()
                                }];
                            let mut ib = self.statements[stmt_idx].borrow().block.clone();
                            ib.insert(0, Some(nil_stmt));
                            self.statements[stmt_idx].borrow_mut().block = ib;

                            let mut ref_ = SlotScopeRef::default();
                            function
                                .borrow_mut()
                                .slot_scope_collector
                                .close_scope(k as u8, &mut ref_, local.scope_begin);
                            self.statements[nil_stmt]
                                .borrow_mut()
                                .assignment
                                .variables[0]
                                .slot_scope = Some(ref_);

                            if k as u8 == last_var_slot.wrapping_add(1) {
                                break;
                            }
                            k = k.wrapping_sub(1);
                        }
                        break;
                    }
                }
                _ => {}
            }

            // ---- condition handling (ast.cpp:1029-1369) ----
            // Re-read the instruction id: the Declaration arm above may have
            // cleared it (C++ reads `block[i]->instruction.id` here).
            let current_id = stmt.borrow().instruction.id;
            let mut id;
            if current_id != INVALID_ID {
                id = current_id;
                let info = BlockInfo::new(block.as_slice(), i, previous_block);
                let target_label =
                    self.get_label_from_next_statement(function, &info, false, true);
                let extended_target_label =
                    self.get_label_from_next_statement(function, &info, true, true);
                if let Some(new_i) = self.build_slot_scopes_condition(
                    function,
                    block,
                    i,
                    id,
                    target_label,
                    extended_target_label,
                ) {
                    i = new_i;
                    continue;
                }
            } else {
                id = function
                    .borrow()
                    .slot_scope_collector
                    .previous_id
                    .wrapping_sub(1);
            }

            function
                .borrow_mut()
                .slot_scope_collector
                .begin_upvalue_scopes(id);

            if let Some(fn_idx) = stmt.borrow().function {
                let upvalues = self.functions[fn_idx].borrow().upvalues.clone();
                let vars = stmt.borrow().assignment.variables.clone();
                let last_var_slot = vars.last().map(|v| v.slot);
                // Port of the C++ loop:
                //   for (uint8_t j = block[i]->function->upvalues.size(); j--;) {
                //       if (!...->local) continue;
                //       if (...->slot == block[i]->assignment.variables.back().slot)
                //           block[i]->function->assignmentSlotIsUpvalue = true;
                //       function.slotScopeCollector.add_to_scope(...);
                //   }
                // Note the scopes are added to the *parent* function's
                // collector (`function`), matching ast.cpp.
                for j in (0..upvalues.len()).rev() {
                    let uv = &upvalues[j];
                    if !uv.is_local {
                        continue;
                    }
                    if let Some(ls) = last_var_slot {
                        if uv.slot == ls {
                            self.functions[fn_idx].borrow_mut()
                                .assignment_slot_is_upvalue = true;
                        }
                    }
                    let mut ref_ = uv.slot_scope.unwrap_or_default();
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .add_to_scope(uv.slot, &mut ref_, id);
                    self.functions[fn_idx].borrow_mut().upvalues[j].slot_scope =
                        Some(ref_);
                }
            }

            let vars = stmt.borrow().assignment.variables.clone();
            for j in (0..vars.len()).rev() {
                let v = &vars[j];
                match v.ty {
                    VariableType::Slot => {
                        if stmt_ty != StatementType::Declaration
                            || function
                                .borrow()
                                .slot_scope_collector
                                .slot_infos[v.slot as usize]
                                .min_scope_begin
                                >= id
                        {
                            let mut ref_ = v.slot_scope.unwrap_or_default();
                            function
                                .borrow_mut()
                                .slot_scope_collector
                                .close_scope(v.slot, &mut ref_, id);
                            // C++ passes `variables[j].slotScope` by reference so the
                            // closed scope is stored into the variable; mirror that.
                            self.statements[stmt_idx].borrow_mut().assignment.variables[j]
                                .slot_scope = Some(ref_);
                        } else {
                            let index = function
                                .borrow()
                                .slot_scope_collector
                                .slot_infos[v.slot as usize]
                                .min_scope_begin;
                            function
                                .borrow_mut()
                                .slot_scope_collector
                                .slot_infos[v.slot as usize]
                                .min_scope_begin = INVALID_ID;
                            let mut ref_ = v.slot_scope.unwrap_or_default();
                            function
                                .borrow_mut()
                                .slot_scope_collector
                                .close_scope(v.slot, &mut ref_, id);
                            function
                                .borrow_mut()
                                .slot_scope_collector
                                .slot_infos[v.slot as usize]
                                .min_scope_begin = index;
                            self.statements[stmt_idx].borrow_mut().assignment.variables[j]
                                .slot_scope = Some(ref_);
                        }
                    }
                    VariableType::TableIndex => {
                        if let Some(table_idx) = v.table {
                            let table_slot = match &self.expressions[table_idx].borrow().data {
                                ExpressionData::Variable(tv) => tv.slot,
                                _ => 0,
                            };
                            // C++ passes the table variable's `slotScope` member by
                            // reference; it may still be null and add_to_scope assigns
                            // it unconditionally.
                            let table_scope = match &self.expressions[table_idx].borrow().data {
                                ExpressionData::Variable(tv) => tv.slot_scope,
                                _ => None,
                            };
                            let mut ref_ = table_scope.unwrap_or_default();
                            function
                                .borrow_mut()
                                .slot_scope_collector
                                .add_to_scope(table_slot, &mut ref_, id);
                            if let ExpressionData::Variable(tv) =
                                &mut self.expressions[table_idx].borrow_mut().data
                            {
                                tv.slot_scope = Some(ref_);
                            }
                        }
                    }
                    _ => {}
                }
            }

            let open_slots = stmt.borrow().assignment.open_slots.clone();
            for os in open_slots.iter().rev() {
                let slot = match &self.expressions[*os].borrow().data {
                    ExpressionData::Variable(v) => v.slot,
                    _ => 0,
                };
                // C++ passes the expression variable's `slotScope` member by
                // reference; it may still be null and add_to_scope assigns it.
                let scope = match &self.expressions[*os].borrow().data {
                    ExpressionData::Variable(v) => v.slot_scope,
                    _ => None,
                };
                let mut ref_ = scope.unwrap_or_default();
                function
                    .borrow_mut()
                    .slot_scope_collector
                    .add_to_scope(slot, &mut ref_, id);
                if let ExpressionData::Variable(tv) =
                    &mut self.expressions[*os].borrow_mut().data
                {
                    tv.slot_scope = Some(ref_);
                }
            }

            if current_id != INVALID_ID {
                function
                    .borrow_mut()
                    .slot_scope_collector
                    .previous_id = id;

                let instr_label = stmt.borrow().instruction.label;
                if function.borrow().is_valid_label(instr_label) {
                    id = function.borrow().get_scope_end_from_label(instr_label);
                    if id > current_id {
                        function
                            .borrow_mut()
                            .slot_scope_collector
                            .merge_scopes(id);
                    }
                    // Evaluate the argument before the mutable borrow (the
                    // receiver is borrowed first otherwise).
                    let scope_begin = function
                        .borrow()
                        .get_scope_begin_from_label(instr_label, id);
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .extend_scopes(scope_begin);
                }
            }
        }

    }

    /// Variable slot of an expression when the expression is a variable.
    ///
    /// C++ reads `expression->variable->slot` unconditionally in the positions
    /// below; in valid bytecode those expressions always are variables.
    fn expr_variable_slot(&self, expr: usize) -> Option<u8> {
        match &self.expressions[expr].borrow().data {
            ExpressionData::Variable(v) => Some(v.slot),
            _ => None,
        }
    }

    /// The condition-handling section of `build_slot_scopes` (ast.cpp:1029-1369).
    ///
    /// Returns the adjusted loop index (`i + 1 - sum(conditionBlocks sizes)`) when
    /// condition processing happened — the caller must `continue` its statement
    /// loop — or `None` when the caller should fall through to the per-statement
    /// section.
    fn build_slot_scopes_condition(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &[Option<usize>],
        mut i: usize,
        id: u32,
        target_label: u32,
        extended_target_label: u32,
    ) -> Option<usize> {
        let labels_len = function.borrow().labels.len();
        let is_valid_label = |l: u32| -> bool {
            l != INVALID_ID
                && (l as usize) < labels_len
                && !function.borrow().labels[l as usize].jump_ids.is_empty()
        };

        // ---- outer guard (ast.cpp:1035-1039) ----
        if !is_valid_label(target_label) {
            return None;
        }
        let first_jump = function
            .borrow()
            .labels[target_label as usize]
            .jump_ids
            .first()
            .copied()?;
        if first_jump >= id {
            return None;
        }
        // C++ reads `labels[extendedTargetLabel]` even when the label is
        // INVALID_ID (an out-of-bounds read); the sentinel below stands in for
        // that unspecified value.
        let ext_target = if extended_target_label == INVALID_ID
            || (extended_target_label as usize) >= labels_len
        {
            INVALID_ID
        } else {
            function
                .borrow()
                .labels[extended_target_label as usize]
                .target
        };
        let ext_ok = extended_target_label == target_label
            || (extended_target_label != INVALID_ID
                && (ext_target > id || ext_target < first_jump));
        if !ext_ok {
            return None;
        }
        let target_target = function.borrow().labels[target_label as usize].target;

        let mut index = self.get_block_index_from_id(block, first_jump.wrapping_sub(1));
        if index == INVALID_ID as usize {
            return None;
        }

        // ---- detection switch (ast.cpp:1046-1125) ----
        let stmt_i = Rc::clone(&self.statements[block[i].unwrap()]);
        let stmt_i_ty = stmt_i.borrow().ty;
        let idx_stmt = Rc::clone(&self.statements[block[index].unwrap()]);
        let idx_instr_id = idx_stmt.borrow().instruction.id;
        let mut is_possible_condition = false;
        let mut has_bool_construct = false;
        let mut target_slot: u8 = 0;

        match stmt_i_ty {
            StatementType::Condition => {
                let (no_vars, cond_target) = {
                    let s = stmt_i.borrow();
                    (s.assignment.variables.is_empty(), s.instruction.target)
                };
                if no_vars && cond_target == ext_target {
                    let idx_ty = idx_stmt.borrow().ty;
                    match idx_ty {
                        StatementType::Condition => {
                            let (n_exprs, idx_vars) = {
                                let s = idx_stmt.borrow();
                                (
                                    s.assignment.expressions.len(),
                                    s.assignment.variables.clone(),
                                )
                            };
                            if n_exprs == 1 {
                                if !idx_vars.is_empty() {
                                    let slot = idx_vars[idx_vars.len() - 1].slot;
                                    let (active, min_begin) = {
                                        let si = &function.borrow().slot_scope_collector
                                            .slot_infos[slot as usize];
                                        (si.active_slot_scope.is_some(), si.min_scope_begin)
                                    };
                                    if active && min_begin == idx_instr_id {
                                        is_possible_condition = true;
                                        target_slot = slot;
                                    }
                                } else if let Some(expr) = idx_stmt
                                    .borrow()
                                    .assignment
                                    .expressions
                                    .last()
                                    .copied()
                                    .flatten()
                                {
                                    if let Some(vslot) = self.expr_variable_slot(expr) {
                                        let (active, min_begin) = {
                                            let si = &function.borrow().slot_scope_collector
                                                .slot_infos[vslot as usize];
                                            (si.active_slot_scope.is_some(), si.min_scope_begin)
                                        };
                                        if active && min_begin == idx_instr_id {
                                            is_possible_condition = true;
                                            target_slot = vslot;
                                        }
                                    }
                                }
                            }
                        }
                        StatementType::Assignment => {
                            let (idx_vars, idx_expr_back) = {
                                let s = idx_stmt.borrow();
                                (
                                    s.assignment.variables.clone(),
                                    s.assignment.expressions.last().copied().flatten(),
                                )
                            };
                            if idx_vars.len() == 1
                                && idx_vars[0].ty == VariableType::Slot
                            {
                                let slot = idx_vars[0].slot;
                                let (active, min_begin) = {
                                    let si = &function.borrow().slot_scope_collector
                                        .slot_infos[slot as usize];
                                    (si.active_slot_scope.is_some(), si.min_scope_begin)
                                };
                                let const_ok = idx_expr_back
                                    .map(|e| {
                                        self.get_constant_type(e) != ConstantType::Invalid
                                    })
                                    .unwrap_or(false);
                                if active && min_begin == idx_instr_id && const_ok {
                                    is_possible_condition = true;
                                    target_slot = slot;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            StatementType::Assignment => {
                let (vars, expr_back, instr_label_i, instr_id_i) = {
                    let s = stmt_i.borrow();
                    (
                        s.assignment.variables.clone(),
                        s.assignment.expressions.last().copied().flatten(),
                        s.instruction.label,
                        s.instruction.id,
                    )
                };
                if vars.len() == 1 {
                    match vars[0].ty {
                        VariableType::Slot => {
                            let slot = vars[0].slot;
                            let (active, min_begin) = {
                                let si = &function.borrow().slot_scope_collector
                                    .slot_infos[slot as usize];
                                (si.active_slot_scope.is_some(), si.min_scope_begin)
                            };
                            if active && min_begin == idx_instr_id {
                                is_possible_condition = true;
                                target_slot = slot;
                                // ---- bool-construct detection (ast.cpp:1089-1109) ----
                                if i >= 5 && index <= i - 4 {
                                    let s3 =
                                        Rc::clone(&self.statements[block[i - 3].unwrap()]);
                                    let s2 =
                                        Rc::clone(&self.statements[block[i - 2].unwrap()]);
                                    let s1 =
                                        Rc::clone(&self.statements[block[i - 1].unwrap()]);
                                    let cond1 = {
                                        let t3 = s3.borrow();
                                        match t3.ty {
                                            StatementType::Goto | StatementType::Break => {
                                                !is_valid_label(t3.instruction.label)
                                                    && t3.instruction.target == ext_target
                                            }
                                            StatementType::Condition => {
                                                t3.assignment.expressions.len() == 2
                                                    && t3.instruction.target == instr_id_i
                                            }
                                            _ => false,
                                        }
                                    };
                                    let cond2 = expr_back
                                        .map(|e| {
                                            matches!(
                                                &self.expressions[e].borrow().data,
                                                ExpressionData::Constant(c)
                                                    if c.ty == ConstantKind::True
                                            )
                                        })
                                        .unwrap_or(false);
                                    let cond3 = {
                                        let t1 = s1.borrow();
                                        matches!(t1.ty, StatementType::Goto | StatementType::Break)
                                            && !is_valid_label(t1.instruction.label)
                                            && t1.instruction.target == target_target
                                    };
                                    let cond4 = {
                                        let t2 = s2.borrow();
                                        t2.ty == StatementType::Assignment
                                            && t2.assignment
                                                .expressions
                                                .last()
                                                .copied()
                                                .flatten()
                                                .map(|e| {
                                                    matches!(
                                                        &self.expressions[e].borrow().data,
                                                        ExpressionData::Constant(c)
                                                            if c.ty == ConstantKind::False
                                                    )
                                                })
                                                .unwrap_or(false)
                                    };
                                    let cond5 = is_valid_label(instr_label_i)
                                        || is_valid_label(s2.borrow().instruction.label);
                                    if cond1 && cond2 && cond3 && cond4 && cond5 {
                                        has_bool_construct = true;
                                    }
                                }
                            }
                        }
                        VariableType::TableIndex => {
                            let table_slot = vars[0]
                                .table
                                .and_then(|t| self.expr_variable_slot(t));
                            if let Some(ts) = table_slot {
                                let (active, min_begin) = {
                                    let si = &function.borrow().slot_scope_collector
                                        .slot_infos[ts as usize];
                                    (si.active_slot_scope.is_some(), si.min_scope_begin)
                                };
                                if active && min_begin == idx_instr_id {
                                    is_possible_condition = true;
                                    target_slot = ts;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }

        if !is_possible_condition {
            return None;
        }

        // ---- conditionBlocks construction (ast.cpp:1127-1269) ----
        let mut condition_blocks: Vec<Vec<Option<usize>>> = Vec::new();
        if has_bool_construct {
            condition_blocks = vec![
                vec![Some(block[i].unwrap())],
                vec![Some(block[i - 2].unwrap()), Some(block[i - 1].unwrap())],
            ];
            index = if self.statements[block[i - 3].unwrap()].borrow().ty
                == StatementType::Condition
            {
                i - 3
            } else {
                i - 4
            };
        } else {
            index = i;
        }

        if !has_bool_construct || index == i - 4 {
            is_possible_condition = false;
            let idx_ty = idx_stmt.borrow().ty;
            let idx_vars = idx_stmt.borrow().assignment.variables.clone();
            let idx_target = idx_stmt.borrow().instruction.target;
            let mut enter_scan = false;
            if idx_ty == StatementType::Assignment
                && idx_vars.len() == 1
                && idx_vars[0].ty == VariableType::Slot
            {
                if idx_vars[0].slot == target_slot {
                    is_possible_condition = true;
                }
            } else if (idx_ty == StatementType::Assignment
                && idx_vars.len() == 1
                && idx_vars[0].ty == VariableType::TableIndex
                && idx_vars[0].table.and_then(|t| self.expr_variable_slot(t))
                    == Some(target_slot))
                || (idx_ty == StatementType::Condition
                    && idx_target == ext_target
                    && idx_vars.is_empty())
            {
                enter_scan = true;
            }

            if enter_scan {
                // ---- while (index--) scan (ast.cpp:1154-1181) ----
                let x_idx = if has_bool_construct { i - 4 } else { i };
                let x_id = self.statements[block[x_idx].unwrap()].borrow().instruction.id;
                loop {
                    // C++ `while (index--)` wraps at 0 and reads out of bounds;
                    // treat the scan as exhausted instead.
                    if index == 0 {
                        is_possible_condition = false;
                        break;
                    }
                    index -= 1;
                    let s = Rc::clone(&self.statements[block[index].unwrap()]);
                    let s_ty = s.borrow().ty;
                    let mut do_break = false;
                    match s_ty {
                        StatementType::Condition => {
                            let (no_vars, s_target) = {
                                let t = s.borrow();
                                (t.assignment.variables.is_empty(), t.instruction.target)
                            };
                            if no_vars && s_target == ext_target {
                                continue;
                            }
                            // C++ falls through to the GOTO/BREAK body.
                            if s_target == target_target
                                || s_target == ext_target
                                || s_target > x_id
                            {
                                do_break = true;
                            }
                        }
                        StatementType::Goto | StatementType::Break => {
                            let s_target = s.borrow().instruction.target;
                            if s_target == target_target
                                || s_target == ext_target
                                || s_target > x_id
                            {
                                do_break = true;
                            }
                        }
                        StatementType::Assignment => {
                            let (vars, is_tc, instr_id_s) = {
                                let t = s.borrow();
                                (
                                    t.assignment.variables.clone(),
                                    t.assignment.is_table_constructor,
                                    t.instruction.id,
                                )
                            };
                            if vars.len() == 1
                                && vars[0].ty == VariableType::Slot
                                && vars[0].slot == target_slot
                            {
                                if is_tc
                                    && (!has_bool_construct || instr_id_s > first_jump)
                                    && function
                                        .borrow()
                                        .is_valid_block_range(instr_id_s, x_id, true)
                                {
                                    is_possible_condition = true;
                                }
                                do_break = true;
                            }
                            // else: default -> continue
                        }
                        _ => {
                            // default -> continue
                        }
                    }
                    if do_break {
                        break;
                    }
                }
            }
        }

        // ---- for (blockIndex = ...; isPossibleCondition;) (ast.cpp:1185-1269) ----
        if is_possible_condition {
            let mut block_index = if has_bool_construct { i - 3 } else { i };
            while is_possible_condition {
                let idx_instr_id2 =
                    self.statements[block[index].unwrap()].borrow().instruction.id;
                if idx_instr_id2 < first_jump {
                    condition_blocks.push(if index <= block_index {
                        block[index..=block_index].to_vec()
                    } else {
                        Vec::new()
                    });
                    break;
                }

                is_possible_condition = false;

                // ---- while (index--) scan (ast.cpp:1193-1268) ----
                loop {
                    if index == 0 {
                        is_possible_condition = false;
                        break;
                    }
                    index -= 1;
                    let s = Rc::clone(&self.statements[block[index].unwrap()]);
                    let s_ty = s.borrow().ty;
                    let jumps_to_t = match s_ty {
                        StatementType::Condition
                        | StatementType::Goto
                        | StatementType::Break => {
                            s.borrow().instruction.target == target_target
                        }
                        _ => false,
                    };
                    if !jumps_to_t {
                        continue;
                    }

                    condition_blocks.push(if index + 1 <= block_index {
                        block[index + 1..=block_index].to_vec()
                    } else {
                        Vec::new()
                    });
                    block_index = index;

                    // ---- second switch (ast.cpp:1206-1265) ----
                    match s_ty {
                        StatementType::Condition => {
                            let (n_exprs, vars, cond_label, cond_expr_back) = {
                                let t = s.borrow();
                                (
                                    t.assignment.expressions.len(),
                                    t.assignment.variables.clone(),
                                    t.instruction.label,
                                    t.assignment.expressions.last().copied().flatten(),
                                )
                            };
                            if n_exprs != 1 {
                                break;
                            }
                            if !vars.is_empty() {
                                if vars[vars.len() - 1].slot == target_slot {
                                    is_possible_condition = true;
                                }
                            } else if index != 0
                                && cond_expr_back
                                    .and_then(|e| self.expr_variable_slot(e))
                                    == Some(target_slot)
                            {
                                index -= 1;
                                let prev =
                                    Rc::clone(&self.statements[block[index].unwrap()]);
                                let prev_ty = prev.borrow().ty;
                                let prev_vars = prev.borrow().assignment.variables.clone();
                                let prev_target = prev.borrow().instruction.target;
                                let prev_table_slot = if prev_ty
                                    == StatementType::Assignment
                                    && prev_vars.len()
                                    == 1
                                    && prev_vars[0].ty == VariableType::TableIndex
                                {
                                    prev_vars[0]
                                        .table
                                        .and_then(|t| self.expr_variable_slot(t))
                                } else {
                                    None
                                };
                                let bi_id = self
                                    .statements[block[block_index].unwrap()]
                                    .borrow()
                                    .instruction
                                    .id;
                                if prev_ty == StatementType::Assignment
                                    && prev_vars.len() == 1
                                    && prev_vars[0].ty == VariableType::Slot
                                {
                                    if prev_vars[0].slot == target_slot
                                        && !is_valid_label(cond_label)
                                    {
                                        is_possible_condition = true;
                                    }
                                } else if (prev_ty == StatementType::Assignment
                                    && prev_vars.len() == 1
                                    && prev_vars[0].ty == VariableType::TableIndex
                                    && prev_table_slot == Some(target_slot)
                                    && !is_valid_label(cond_label))
                                    || (prev_ty == StatementType::Condition
                                        && prev_target == bi_id
                                        && prev_vars.is_empty())
                                {
                                    // ---- inner while (index--) scan (ast.cpp:1227-1251) ----
                                    loop {
                                        if index == 0 {
                                            is_possible_condition = false;
                                            break;
                                        }
                                        index -= 1;
                                        let s2 =
                                            Rc::clone(&self.statements[block[index].unwrap()]);
                                        let s2_ty = s2.borrow().ty;
                                        let mut do_break = false;
                                        match s2_ty {
                                            StatementType::Condition => {
                                                let (no_vars, s2_target) = {
                                                    let t = s2.borrow();
                                                    (
                                                        t.assignment.variables.is_empty(),
                                                        t.instruction.target,
                                                    )
                                                };
                                                if no_vars && s2_target == bi_id {
                                                    continue;
                                                }
                                                if s2_target == target_target
                                                    || s2_target == ext_target
                                                    || s2_target >= bi_id
                                                {
                                                    do_break = true;
                                                }
                                            }
                                            StatementType::Goto | StatementType::Break => {
                                                let s2_target = s2.borrow().instruction.target;
                                                if s2_target == target_target
                                                    || s2_target == ext_target
                                                    || s2_target >= bi_id
                                                {
                                                    do_break = true;
                                                }
                                            }
                                            StatementType::Assignment => {
                                                let (vars2, is_tc2, instr_id_s2) = {
                                                    let t = s2.borrow();
                                                    (
                                                        t.assignment.variables.clone(),
                                                        t.assignment.is_table_constructor,
                                                        t.instruction.id,
                                                    )
                                                };
                                                if vars2.len() == 1
                                                    && vars2[0].ty == VariableType::Slot
                                                    && vars2[0].slot == target_slot
                                                {
                                                    if is_tc2
                                                        && function.borrow().is_valid_block_range(
                                                            instr_id_s2, bi_id, true,
                                                        )
                                                    {
                                                        is_possible_condition = true;
                                                    }
                                                    do_break = true;
                                                }
                                                // else: default -> continue
                                            }
                                            _ => {
                                                // default -> continue
                                            }
                                        }
                                        if do_break {
                                            break;
                                        }
                                    }
                                }
                            }
                            break;
                        }
                        StatementType::Goto | StatementType::Break => {
                            // C++ `if (index-- && ...)`: index-- always runs, but
                            // when it wrapped at 0 the condition is false and the
                            // (unused) wrapped value never is read again.
                            if index != 0 {
                                index -= 1;
                                let prev =
                                    Rc::clone(&self.statements[block[index].unwrap()]);
                                let prev_ty = prev.borrow().ty;
                                let prev_vars = prev.borrow().assignment.variables.clone();
                                let prev_expr_back = prev
                                    .borrow()
                                    .assignment
                                    .expressions
                                    .last()
                                    .copied()
                                    .flatten();
                                if prev_ty == StatementType::Assignment
                                    && prev_vars.len() == 1
                                    && prev_vars[0].ty == VariableType::Slot
                                    && prev_vars[0].slot == target_slot
                                    && prev_expr_back
                                        .map(|e| {
                                            self.get_constant_type(e)
                                                != ConstantType::Invalid
                                        })
                                        .unwrap_or(false)
                                {
                                    is_possible_condition = true;
                                }
                            }
                            break;
                        }
                        _ => {
                            break;
                        }
                    }
                }
            }
        }

        if !is_possible_condition {
            return None;
        }

        // ---- validation loop (ast.cpp:1271-1314) ----
        {
            let mut j = index;
            while j <= i {
                let s = Rc::clone(&self.statements[block[j].unwrap()]);
                let s_ty = s.borrow().ty;
                let mut disqualify = false;
                match s_ty {
                    StatementType::Assignment => {
                        let vars = s.borrow().assignment.variables.clone();
                        if vars.len() == 1 {
                            match vars[0].ty {
                                VariableType::Slot => {
                                    let mut allowed = true;
                                    if let Some(fn_idx) = s.borrow().function {
                                        let upvalues =
                                            self.functions[fn_idx].borrow().upvalues.clone();
                                        for uv in upvalues.iter().rev() {
                                            if !uv.is_local || uv.slot != target_slot {
                                                continue;
                                            }
                                            allowed = false;
                                            break;
                                        }
                                    }
                                    // allowed -> C++ falls through to the
                                    // TABLE_INDEX case -> continue; a conflict
                                    // disqualifies.
                                    if !allowed {
                                        disqualify = true;
                                    }
                                }
                                VariableType::TableIndex => {
                                    // continue -> allowed
                                }
                                _ => {
                                    disqualify = true;
                                }
                            }
                        } else {
                            disqualify = true;
                        }
                    }
                    StatementType::Empty
                    | StatementType::Return
                    | StatementType::NumericFor
                    | StatementType::GenericFor
                    | StatementType::Loop
                    | StatementType::Declaration
                    | StatementType::FunctionCall => {
                        disqualify = true;
                    }
                    StatementType::Goto | StatementType::Break => {
                        let (label, instr_ty, instr_target, instr_id_s) = {
                            let t = s.borrow();
                            (
                                t.instruction.label,
                                t.instruction.ty,
                                t.instruction.target,
                                t.instruction.id,
                            )
                        };
                        if is_valid_label(label) || instr_ty != BC_OP::Jmp {
                            disqualify = true;
                        } else if instr_target != target_target
                            && instr_target != ext_target
                            && (instr_target > id || instr_target <= instr_id_s)
                        {
                            disqualify = true;
                        }
                        // else -> falls to default -> continue
                    }
                    StatementType::Condition => {
                        let (instr_target, instr_id_s) = {
                            let t = s.borrow();
                            (t.instruction.target, t.instruction.id)
                        };
                        if instr_target != target_target
                            && instr_target != ext_target
                            && (instr_target > id || instr_target <= instr_id_s)
                        {
                            disqualify = true;
                        }
                    }
                    _ => {
                        // default -> continue
                    }
                }
                if disqualify {
                    is_possible_condition = false;
                    break;
                }
                j += 1;
            }
        }

        if !is_possible_condition {
            return None;
        }

        // ---- validation loop 2 (ast.cpp:1316-1325) ----
        {
            'outer: for j in (0..condition_blocks.len()).rev() {
                let blk = &condition_blocks[j];
                for k in (0..blk.len()).rev() {
                    let s = &self.statements[blk[k].unwrap()];
                    let label = s.borrow().instruction.label;
                    let sid = s.borrow().instruction.id;
                    let last_jump = function
                        .borrow()
                        .labels
                        .get(label as usize)
                        .and_then(|l| l.jump_ids.last().copied());
                    if !is_valid_label(label) || last_jump.unwrap_or(0) < sid {
                        continue;
                    }
                    is_possible_condition = false;
                    break 'outer;
                }
            }
        }

        if !is_possible_condition {
            return None;
        }

        // ---- processing (ast.cpp:1327-1364) ----
        let target_slot_scope = function
            .borrow()
            .slot_scope_collector
            .slot_infos[target_slot as usize]
            .active_slot_scope;
        function
            .borrow_mut()
            .slot_scope_collector
            .slot_infos[target_slot as usize]
            .min_scope_begin = INVALID_ID;
        i = i.wrapping_add(1); // i++

        let n = condition_blocks.len();
        let mut j = 0;
        while j < n {
            let back_is_condition = condition_blocks[j]
                .last()
                .copied()
                .flatten()
                .map(|idx| {
                    self.statements[idx].borrow().ty == StatementType::Condition
                })
                .unwrap_or(false);
            if j != 0 && (!has_bool_construct || j != 2 || !back_is_condition) {
                if let Some(t) = target_slot_scope {
                    let cur = function.borrow().slot_scope_collector.resolve(&t);
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .scopes[cur.scope]
                        .borrow_mut()
                        .usages += 1;
                }
                function
                    .borrow_mut()
                    .slot_scope_collector
                    .slot_infos[target_slot as usize]
                    .active_slot_scope = target_slot_scope;
            }

            let mut cond_block = condition_blocks[j].clone();
            {
                let fn_clone = Rc::clone(function);
                self.build_slot_scopes(&fn_clone, &mut cond_block, None);
            }
            i = i.wrapping_sub(condition_blocks[j].len());
            let active_now = function
                .borrow()
                .slot_scope_collector
                .slot_infos[target_slot as usize]
                .active_slot_scope;
            if active_now.is_none() || j == n - 1 {
                j += 1;
                continue;
            }

            // ---- merge while loop (ast.cpp:1345-1356) ----
            loop {
                let back_storage = function
                    .borrow()
                    .slot_scope_collector
                    .slot_infos[target_slot as usize]
                    .slot_scopes
                    .last()
                    .copied();
                let back_storage = match back_storage {
                    Some(s) => s,
                    None => break, // defensive; C++ would read an empty vector
                };
                let target_link = target_slot_scope.and_then(|t| t.link);
                if Some(back_storage) == target_link {
                    break;
                }

                let back_ref =
                    function.borrow().slot_scope_collector.slot_scopes[back_storage];
                let back_scope = back_ref.scope;
                let target_cur = target_slot_scope
                    .map(|t| function.borrow().slot_scope_collector.resolve(&t));

                if let Some(tc) = target_cur {
                    let back_usages = function
                        .borrow()
                        .slot_scope_collector
                        .scopes[back_scope]
                        .borrow()
                        .usages;
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .scopes[tc.scope]
                        .borrow_mut()
                        .usages += back_usages + 1;

                    // Redirect the merged scopes of `back` to target
                    // (C++ `*(*back)->mergedScopes[k] = *targetSlotScope`).
                    let back_merged = function
                        .borrow()
                        .slot_scope_collector
                        .scopes[back_scope]
                        .borrow()
                        .merged_scopes
                        .clone();
                    for k in back_merged.iter() {
                        function
                            .borrow_mut()
                            .slot_scope_collector
                            .slot_scopes[*k] = tc;
                    }

                    // target.mergedScopes.insert(begin, back.mergedScopes...);
                    // push &back->slotScope (== back_ref.scope by the storage
                    // invariant).
                    let mut new_merged = back_merged;
                    new_merged.extend(
                        function
                            .borrow()
                            .slot_scope_collector
                            .scopes[tc.scope]
                            .borrow()
                            .merged_scopes
                            .clone(),
                    );
                    new_merged.push(back_ref.scope);
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .scopes[tc.scope]
                        .borrow_mut()
                        .merged_scopes = new_merged;

                    // *slotScopes.back() = *targetSlotScope
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .slot_scopes[back_storage] = tc;
                }
                function
                    .borrow_mut()
                    .slot_scope_collector
                    .slot_infos[target_slot as usize]
                    .slot_scopes
                    .pop();
            }

            function
                .borrow_mut()
                .slot_scope_collector
                .slot_infos[target_slot as usize]
                .active_slot_scope = target_slot_scope;
            let scope_end = target_slot_scope
                .map(|t| {
                    let cur = function.borrow().slot_scope_collector.resolve(&t);
                    function
                        .borrow()
                        .slot_scope_collector
                        .scopes[cur.scope]
                        .borrow()
                        .scope_end
                })
                .unwrap_or(INVALID_ID);
            function
                .borrow_mut()
                .slot_scope_collector
                .extend_scope(
                    target_slot,
                    function
                        .borrow()
                        .get_scope_begin_from_label(target_label, scope_end),
                );
            break; // leaves the j loop (ast.cpp:1360)
        }

        Some(i)
    }

    /// Port of `eliminate_conditions` (ast.cpp:2041-2507).
    fn eliminate_conditions(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &mut Vec<Option<usize>>,
        previous_block: Option<&BlockInfo>,
    ) {
        // ---- first loop (ast.cpp:2049-2387) ----
        let mut i = block.len();
        while i > 0 {
            i -= 1;
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            let stmt_id = stmt.borrow().instruction.id;
            if stmt_id == INVALID_ID {
                continue;
            }

            let (target_label, extended_target_label) = {
                let info = BlockInfo::new(block.as_slice(), i, previous_block);
                (
                    self.get_label_from_next_statement(function, &info, false, false),
                    self.get_label_from_next_statement(function, &info, true, false),
                )
            };

            let (tl_valid, tl_front, tl_target) = {
                let f = function.borrow();
                if f.is_valid_label(target_label) {
                    let l = &f.labels[target_label as usize];
                    (
                        true,
                        l.jump_ids.first().copied().unwrap_or(INVALID_ID),
                        l.target,
                    )
                } else {
                    (false, INVALID_ID, INVALID_ID)
                }
            };
            if !tl_valid || tl_front > stmt_id {
                continue;
            }

            // C++ indexes `labels[extendedTargetLabel]` directly; an invalid
            // index there would be UB. Out-of-range reads yield INVALID_ID.
            let ext_target_of = |ext: u32| -> u32 {
                function
                    .borrow()
                    .labels
                    .get(ext as usize)
                    .map(|l| l.target)
                    .unwrap_or(INVALID_ID)
            };

            // Determine the assignment index (C++ switch on block[i]->type).
            let stmt_ty = stmt.borrow().ty;
            let assignment_index: usize = match stmt_ty {
                StatementType::Condition => {
                    let (jump_ids, label_target) = {
                        let f = function.borrow();
                        let l = &f.labels[target_label as usize];
                        (l.jump_ids.clone(), l.target)
                    };
                    let mut index = INVALID_ID as usize;
                    for j in (0..jump_ids.len()).rev() {
                        if jump_ids[j] >= label_target {
                            continue;
                        }
                        let idx = self.get_block_index_from_id(block, jump_ids[j] - 1);
                        if idx == INVALID_ID as usize {
                            break;
                        }
                        index = idx;
                        let idx_stmt = Rc::clone(&self.statements[block[idx].unwrap()]);
                        let idx_ty = idx_stmt.borrow().ty;
                        if idx_ty == StatementType::Condition {
                            if idx_stmt.borrow().assignment.variables.is_empty() {
                                let exprs = idx_stmt.borrow().assignment.expressions.clone();
                                let single_slot = exprs.len() == 1
                                    && match &self
                                        .expressions
                                        [exprs[0].unwrap_or(0)]
                                        .borrow()
                                        .data
                                    {
                                        ExpressionData::Variable(v) => {
                                            v.ty == VariableType::Slot
                                        }
                                        _ => false,
                                    };
                                index = INVALID_ID as usize;
                                if target_label == extended_target_label || single_slot {
                                    // C++ `continue` inside the inner switch:
                                    // try the next (smaller) jump id.
                                    continue;
                                }
                                break;
                            }
                            // Variables present (ISTC/ISFC): keep index.
                            break;
                        } else if idx_ty == StatementType::Assignment {
                            // C++ falls through to `default` (index = INVALID)
                            // when this check fails.
                            let mut ok = false;
                            if idx + 1 < block.len() {
                                let next_stmt =
                                    Rc::clone(&self.statements[block[idx + 1].unwrap()]);
                                let nty = next_stmt.borrow().ty;
                                ok = (nty == StatementType::Goto
                                    || nty == StatementType::Break)
                                    && next_stmt.borrow().instruction.ty == BC_OP::Jmp;
                            }
                            if ok {
                                let vars = idx_stmt.borrow().assignment.variables.clone();
                                ok = vars.len() == 1 && vars[0].ty == VariableType::Slot;
                            }
                            if ok {
                                let last = idx_stmt
                                    .borrow()
                                    .assignment
                                    .expressions
                                    .last()
                                    .copied()
                                    .flatten();
                                ok = last
                                    .map(|e| {
                                        matches!(
                                            &self.expressions[e].borrow().data,
                                            ExpressionData::Constant(_)
                                        ) && self.get_constant_type(e) != ConstantType::Invalid
                                    })
                                    .unwrap_or(false);
                            }
                            if ok {
                                break;
                            }
                            index = INVALID_ID as usize;
                            break;
                        } else {
                            index = INVALID_ID as usize;
                            break;
                        }
                    }
                    if index == INVALID_ID as usize {
                        continue;
                    }
                    index
                }
                StatementType::Goto | StatementType::Break => {
                    if i == 0 {
                        continue;
                    }
                    let prev = Rc::clone(&self.statements[block[i - 1].unwrap()]);
                    let ok = !function
                        .borrow()
                        .is_valid_label(stmt.borrow().instruction.label)
                        && stmt.borrow().instruction.ty == BC_OP::Jmp
                        && stmt.borrow().instruction.target == tl_target
                        && prev.borrow().ty == StatementType::Assignment
                        && {
                            let vars = prev.borrow().assignment.variables.clone();
                            vars.len() == 1 && vars[0].ty == VariableType::Slot
                        }
                        && {
                            let last = prev
                                .borrow()
                                .assignment
                                .expressions
                                .last()
                                .copied()
                                .flatten();
                            last.map(|e| {
                                matches!(
                                    &self.expressions[e].borrow().data,
                                    ExpressionData::Constant(_)
                                ) && self.get_constant_type(e) != ConstantType::Invalid
                            })
                            .unwrap_or(false)
                        };
                    if !ok {
                        continue;
                    }
                    i - 1
                }
                StatementType::Assignment => {
                    let vars = stmt.borrow().assignment.variables.clone();
                    if vars.len() == 1 && vars[0].ty == VariableType::Slot {
                        i
                    } else {
                        continue;
                    }
                }
                _ => continue,
            };

            let mut index = assignment_index;
            let mut has_bool_construct = false;

            // hasBoolConstruct detection (ast.cpp:2155-2225). The C++ guard
            // `block[i]->type == ASSIGNMENT` implies assignment_index == i
            // inside this block.
            if i >= 3 && stmt_ty == StatementType::Assignment {
                let last = stmt
                    .borrow()
                    .assignment
                    .expressions
                    .last()
                    .copied()
                    .flatten();
                let is_true_const = last
                    .map(|e| {
                        matches!(
                            &self.expressions[e].borrow().data,
                            ExpressionData::Constant(c) if c.ty == ConstantKind::True
                        )
                    })
                    .unwrap_or(false);
                let m1 = Rc::clone(&self.statements[block[i - 1].unwrap()]);
                let m1_ty = m1.borrow().ty;
                let m1_ok = (m1_ty == StatementType::Goto || m1_ty == StatementType::Break)
                    && !function
                        .borrow()
                        .is_valid_label(m1.borrow().instruction.label)
                    && m1.borrow().instruction.ty == BC_OP::Jmp
                    && m1.borrow().instruction.target == tl_target;
                let m2 = Rc::clone(&self.statements[block[i - 2].unwrap()]);
                let m2_last = m2
                    .borrow()
                    .assignment
                    .expressions
                    .last()
                    .copied()
                    .flatten();
                let m2_is_false_const = m2_last
                    .map(|e| {
                        matches!(
                            &self.expressions[e].borrow().data,
                            ExpressionData::Constant(c) if c.ty == ConstantKind::False
                        )
                    })
                    .unwrap_or(false);
                let m2_vars = m2.borrow().assignment.variables.clone();
                let stmt_vars = stmt.borrow().assignment.variables.clone();
                let m2_ok = m2.borrow().ty == StatementType::Assignment
                    && m2_is_false_const
                    && m2_vars.len() == 1
                    && m2_vars[0].ty == VariableType::Slot
                    && m2_vars[0].slot
                        == stmt_vars
                            .last()
                            .map(|v| v.slot)
                            .unwrap_or(u8::MAX);

                if is_true_const && m1_ok && m2_ok {
                    let m3 = Rc::clone(&self.statements[block[i - 3].unwrap()]);
                    let m3_ty = m3.borrow().ty;
                    if m3_ty == StatementType::Condition {
                        if m3.borrow().assignment.expressions.len() == 2
                            && m3.borrow().instruction.target == stmt_id
                        {
                            has_bool_construct = true;
                        }
                    } else if m3_ty == StatementType::Goto || m3_ty == StatementType::Break {
                        if i >= 4 {
                            let m3_label_ok =
                                !function.borrow().is_valid_label(m3.borrow().instruction.label)
                                    || {
                                        let jl = m3.borrow().instruction.label;
                                        let l = &function.borrow().labels[jl as usize];
                                        l.jump_ids.len() == 1
                                            && {
                                                let m4 =
                                                    self.statements[block[i - 4].unwrap()]
                                                        .borrow();
                                                m4.ty == StatementType::Condition
                                                    && !m4.assignment.variables.is_empty()
                                            }
                                    };
                            let m3_ok = m3_label_ok
                                && m3.borrow().instruction.ty == BC_OP::Jmp
                                && m3.borrow().instruction.target
                                    == ext_target_of(extended_target_label)
                                && (function
                                    .borrow()
                                    .is_valid_label(stmt.borrow().instruction.label)
                                    || function
                                        .borrow()
                                        .is_valid_label(
                                            self.statements[block[i - 2].unwrap()]
                                                .borrow()
                                                .instruction
                                                .label,
                                        ));
                            if m3_ok {
                                has_bool_construct = true;
                            }
                        }
                    }

                    if has_bool_construct {
                        let stmt_label = stmt.borrow().instruction.label;
                        let m2_label =
                            self.statements[block[i - 2].unwrap()].borrow().instruction.label;
                        let guard = (function.borrow().is_valid_label(stmt_label)
                            && function.borrow().labels[stmt_label as usize]
                                .jump_ids
                                .last()
                                .copied()
                                .unwrap_or(0)
                                >= stmt_id)
                            || (function.borrow().is_valid_label(m2_label)
                                && function.borrow().labels[m2_label as usize]
                                    .jump_ids
                                    .last()
                                    .copied()
                                    .unwrap_or(0)
                                    >= self.statements[block[i - 2].unwrap()]
                                        .borrow()
                                        .instruction
                                        .id);
                        if guard {
                            continue;
                        }

                        if function.borrow().is_valid_label(stmt_label) {
                            let jump_ids = function.borrow().labels[stmt_label as usize]
                                .jump_ids
                                .clone();
                            for j in (0..jump_ids.len()).rev() {
                                let target_index =
                                    self.get_block_index_from_id(block, jump_ids[j] - 1);
                                if target_index == INVALID_ID as usize
                                    || self.statements[block[target_index].unwrap()]
                                        .borrow()
                                        .ty
                                        != StatementType::Condition
                                    || !self.statements[block[target_index].unwrap()]
                                        .borrow()
                                        .assignment
                                        .variables
                                        .is_empty()
                                {
                                    index = INVALID_ID as usize;
                                    break;
                                }
                                if self.statements[block[target_index].unwrap()]
                                    .borrow()
                                    .assignment
                                    .expressions
                                    .is_empty()
                                {
                                    has_bool_construct = false;
                                    break;
                                }
                            }
                        }

                        if has_bool_construct && function.borrow().is_valid_label(m2_label) {
                            let jump_ids = function.borrow().labels[m2_label as usize]
                                .jump_ids
                                .clone();
                            for j in (0..jump_ids.len()).rev() {
                                let target_index =
                                    self.get_block_index_from_id(block, jump_ids[j] - 1);
                                if target_index == INVALID_ID as usize
                                    || self.statements[block[target_index].unwrap()]
                                        .borrow()
                                        .ty
                                        != StatementType::Condition
                                {
                                    index = INVALID_ID as usize;
                                    break;
                                }
                                if self.statements[block[target_index].unwrap()]
                                    .borrow()
                                    .assignment
                                    .expressions
                                    .is_empty()
                                    || !self.statements[block[target_index].unwrap()]
                                        .borrow()
                                        .assignment
                                        .variables
                                        .is_empty()
                                {
                                    has_bool_construct = false;
                                    break;
                                }
                            }
                        }

                        if index == INVALID_ID as usize {
                            continue;
                        }
                    }
                }
            }

            // hasEndAssignment / targetIndex (ast.cpp:2227-2229). block[i-3]
            // is only read when has_bool_construct is true (then i >= 3).
            let m3_ty = if has_bool_construct {
                self.statements[block[i - 3].unwrap()].borrow().ty
            } else {
                StatementType::Empty
            };
            let has_end_assignment = if has_bool_construct {
                m3_ty == StatementType::Condition
                    || (i >= 4
                        && self.statements[block[i - 4].unwrap()].borrow().ty
                            == StatementType::Assignment)
            } else {
                stmt_ty == StatementType::Assignment
            };
            let target_index: usize = if has_bool_construct {
                if m3_ty == StatementType::Goto {
                    i.wrapping_sub(if has_end_assignment { 4 } else { 3 })
                } else {
                    i - 2
                }
            } else if has_end_assignment {
                i
            } else {
                i + 1
            };

            // Validation loop (ast.cpp:2231-2290).
            let mut previous_valid_index = INVALID_ID as usize;
            let jump_ids = {
                let f = function.borrow();
                f.labels[target_label as usize].jump_ids.clone()
            };
            for j in (0..jump_ids.len()).rev() {
                if jump_ids[j] > stmt_id {
                    continue;
                }
                if jump_ids[j]
                    < self.statements[block[index].unwrap()].borrow().instruction.id
                {
                    index = self.get_block_index_from_id(block, jump_ids[j] - 1);
                    if has_bool_construct
                        && index == i.wrapping_sub(2)
                        && !function
                            .borrow()
                            .is_valid_label(stmt.borrow().instruction.label)
                    {
                        let l2 =
                            self.statements[block[i - 2].unwrap()].borrow().instruction.label;
                        let front = function
                            .borrow()
                            .labels
                            .get(l2 as usize)
                            .and_then(|l| l.jump_ids.first().copied());
                        let new_index = match front {
                            Some(f) => self.get_block_index_from_id(block, f - 1),
                            None => INVALID_ID as usize,
                        };
                        index = if new_index == INVALID_ID as usize {
                            i.wrapping_sub(2)
                        } else {
                            new_index
                        };
                    }
                }

                // Backward scan over labeled statements (ast.cpp:2251-2266).
                let mut k = i;
                loop {
                    if index == INVALID_ID as usize {
                        break;
                    }
                    let id_index =
                        self.statements[block[index].unwrap()].borrow().instruction.id;
                    let id_k = self.statements[block[k].unwrap()].borrow().instruction.id;
                    if id_index >= id_k {
                        break;
                    }
                    let k_label = self.statements[block[k].unwrap()].borrow().instruction.label;
                    if function.borrow().is_valid_label(k_label) {
                        let (back, front) = {
                            let l = &function.borrow().labels[k_label as usize];
                            (
                                l.jump_ids.last().copied().unwrap_or(INVALID_ID),
                                l.jump_ids.first().copied().unwrap_or(INVALID_ID),
                            )
                        };
                        if back
                            >= self.statements[block[k].unwrap()].borrow().instruction.id
                        {
                            index = INVALID_ID as usize;
                            break;
                        }
                        let mut inner_break = false;
                        while front
                            < self.statements[block[index].unwrap()].borrow().instruction.id
                        {
                            if index == 0 {
                                index = INVALID_ID as usize;
                                inner_break = true;
                                break;
                            }
                            index -= 1;
                        }
                        if inner_break {
                            break;
                        }
                    }
                    if k == 0 {
                        // C++ wraps `k--` here (UB); treat as end of scan.
                        break;
                    }
                    k -= 1;
                }

                if index == INVALID_ID as usize {
                    break;
                }

                // GOTO/BREAK adjustment (ast.cpp:2268-2270).
                let idx_ty = self.statements[block[index].unwrap()].borrow().ty;
                if idx_ty == StatementType::Goto || idx_ty == StatementType::Break {
                    if self.statements[block[index].unwrap()].borrow().instruction.target
                        == tl_target
                        && index > 0
                    {
                        index -= 1;
                    }
                }

                // Forward validation scan (ast.cpp:2271-2288).
                let a_vars = self.statements[block[assignment_index].unwrap()]
                    .borrow()
                    .assignment
                    .variables
                    .clone();
                let a_slot = a_vars.last().map(|v| v.slot).unwrap_or(0);
                let mut k = index;
                let mut valid = true;
                while k < target_index {
                    let k_stmt = Rc::clone(&self.statements[block[k].unwrap()]);
                    let k_ty = k_stmt.borrow().ty;
                    if k_ty == StatementType::Condition {
                        let vars = k_stmt.borrow().assignment.variables.clone();
                        let exprs = k_stmt.borrow().assignment.expressions.clone();
                        let kt = k_stmt.borrow().instruction.target;
                        let kid = k_stmt.borrow().instruction.id;
                        let cont = if !vars.is_empty() {
                            kt == tl_target && vars.last().map(|v| v.slot) == Some(a_slot)
                        } else if kt == tl_target && exprs.len() == 1 {
                            let e = exprs[0].unwrap_or(0);
                            match &self.expressions[e].borrow().data {
                                ExpressionData::Variable(v) => {
                                    v.ty == VariableType::Slot && v.slot == a_slot
                                }
                                _ => false,
                            }
                        } else {
                            let et = ext_target_of(extended_target_label);
                            (kt == et && !has_end_assignment) || (kt > kid && kt < tl_target)
                        };
                        if !cont {
                            valid = false;
                            break;
                        }
                        k += 1;
                    } else if k_ty == StatementType::Assignment {
                        let vars = k_stmt.borrow().assignment.variables.clone();
                        let last = k_stmt
                            .borrow()
                            .assignment
                            .expressions
                            .last()
                            .copied()
                            .flatten();
                        let base_ok = vars.len() == 1
                            && vars[0].ty == VariableType::Slot
                            && vars[0].slot == a_slot
                            && last
                                .map(|e| {
                                    matches!(
                                        &self.expressions[e].borrow().data,
                                        ExpressionData::Constant(_)
                                    ) && self.get_constant_type(e) != ConstantType::Invalid
                                })
                                .unwrap_or(false);
                        if base_ok {
                            k += 1; // C++ `++k` inside the condition
                            let k2_ok = k != target_index
                                && {
                                    let nty = self.statements[block[k].unwrap()].borrow().ty;
                                    nty == StatementType::Goto
                                        || nty == StatementType::Break
                                }
                                && !function
                                    .borrow()
                                    .is_valid_label(
                                        self.statements[block[k].unwrap()]
                                            .borrow()
                                            .instruction
                                            .label,
                                    )
                                && self.statements[block[k].unwrap()].borrow().instruction.ty
                                    == BC_OP::Jmp
                                && self.statements[block[k].unwrap()].borrow().instruction
                                    .target
                                    == tl_target;
                            if k2_ok {
                                k += 1;
                                continue;
                            }
                        }
                        valid = false;
                        break;
                    } else {
                        valid = false;
                        break;
                    }
                    k += 1;
                }

                if !valid {
                    index = INVALID_ID as usize;
                    break;
                }
                previous_valid_index = index;
            }

            if previous_valid_index == INVALID_ID as usize {
                continue;
            }
            index = previous_valid_index;

            // Build the condition graph (ast.cpp:2292-2350).
            let a_stmt = Rc::clone(&self.statements[block[assignment_index].unwrap()]);
            let (a_slot, a_scope) = {
                let vars = a_stmt.borrow().assignment.variables.clone();
                let last = vars.last();
                (
                    last.map(|v| v.slot).unwrap_or(0),
                    last.and_then(|v| v.slot_scope),
                )
            };
            let mut builder = ConditionBuilder::new(
                BuilderType::Assignment,
                target_label,
                if has_bool_construct {
                    stmt.borrow().instruction.label
                } else {
                    INVALID_ID
                },
                if has_bool_construct {
                    self.statements[block[i - 2].unwrap()].borrow().instruction.label
                } else {
                    INVALID_ID
                },
            );

            let mut j = index;
            while j < target_index {
                let j_stmt_idx = block[j].unwrap();
                let j_stmt = Rc::clone(&self.statements[j_stmt_idx]);
                let j_ty = j_stmt.borrow().ty;
                if j_ty == StatementType::Condition {
                    let vars_len = j_stmt.borrow().assignment.variables.len();
                    let exprs = j_stmt.borrow().assignment.expressions.clone();
                    let jt = j_stmt.borrow().instruction.target;
                    let simple_slot = exprs.len() == 1
                        && match &self.expressions[exprs[0].unwrap_or(0)].borrow().data {
                            ExpressionData::Variable(v) => {
                                v.ty == VariableType::Slot && v.slot == a_slot
                            }
                            _ => false,
                        };
                    let use_label = has_end_assignment
                        || vars_len > 0
                        || (if jt == tl_target {
                                target_label != extended_target_label || simple_slot
                            } else {
                                jt != ext_target_of(extended_target_label)
                            });
                    let node_target = if use_label {
                        function.borrow().get_label_from_id(jt)
                    } else {
                        function.borrow().labels.len() as u32
                    };
                    let alt = jt == tl_target
                        && !has_end_assignment
                        && simple_slot
                        && target_label == extended_target_label;
                    let node_type = ConditionBuilder::get_node_type(
                        j_stmt.borrow().instruction.ty,
                        j_stmt.borrow().condition.swapped,
                    );
                    builder.add_node(
                        node_type,
                        j_stmt.borrow().instruction.label,
                        node_target,
                        ExpressionRef::Statement {
                            statement: j_stmt_idx,
                        },
                        alt,
                    );
                    j += 1;
                } else if j_ty == StatementType::Assignment {
                    let last = j_stmt
                        .borrow()
                        .assignment
                        .expressions
                        .last()
                        .copied()
                        .flatten();
                    let node_type =
                        last.and_then(|e| match &self.expressions[e].borrow().data {
                            ExpressionData::Constant(c) => match c.ty {
                                ConstantKind::Nil | ConstantKind::False => {
                                    Some(NodeType::FalsyTest)
                                }
                                ConstantKind::True
                                | ConstantKind::Number
                                | ConstantKind::String => Some(NodeType::TruthyTest),
                                _ => None,
                            },
                            _ => None,
                        });
                    if let Some(nt) = node_type {
                        let next_target = if j + 1 < block.len() {
                            self.statements[block[j + 1].unwrap()].borrow().instruction.target
                        } else {
                            INVALID_ID
                        };
                        builder.add_node(
                            nt,
                            j_stmt.borrow().instruction.label,
                            function.borrow().get_label_from_id(next_target),
                            ExpressionRef::Statement {
                                statement: j_stmt_idx,
                            },
                            false,
                        );
                    }
                    j += 2; // C++ `j++` inside the case plus the loop's `j++`
                } else {
                    j += 1;
                }
            }

            if has_end_assignment {
                if !has_bool_construct {
                    builder.add_node(
                        NodeType::TruthyTest,
                        stmt.borrow().instruction.label,
                        target_label,
                        ExpressionRef::Statement {
                            statement: stmt_idx,
                        },
                        false,
                    );
                } else if self.statements[block[i - 3].unwrap()].borrow().ty
                    == StatementType::Goto
                {
                    let i4 = block[i - 4].unwrap();
                    let label4 = self.statements[i4].borrow().instruction.label;
                    builder.add_node(
                        NodeType::TruthyTest,
                        label4,
                        target_label,
                        ExpressionRef::Statement { statement: i4 },
                        false,
                    );
                }
            } else {
                let slot_expr = self.new_slot(a_slot);
                {
                    let mut e = self.expressions[slot_expr].borrow_mut();
                    if let ExpressionData::Variable(v) = &mut e.data {
                        v.slot_scope = a_scope;
                    }
                }
                builder.local_expressions[0] = Some(slot_expr);
                builder.add_node(
                    NodeType::TruthyTest,
                    function.borrow().labels.len() as u32,
                    target_label,
                    ExpressionRef::Local,
                    false,
                );
            }

            let built = match builder.build_condition(self) {
                Some(b) => b,
                None => continue,
            };
            {
                let mut a = a_stmt.borrow_mut();
                if let Some(last) = a.assignment.expressions.last_mut() {
                    *last = Some(built);
                } else {
                    a.assignment.expressions.push(Some(built));
                }
            }

            // Jump removal + slot scope merging (ast.cpp:2352-2380).
            for j in index..=i {
                let j_stmt_idx = block[j].unwrap();
                let j_stmt = Rc::clone(&self.statements[j_stmt_idx]);
                let j_ty = j_stmt.borrow().ty;
                let mut do_merge = false;
                if j_ty == StatementType::Condition {
                    let jid = j_stmt.borrow().instruction.id;
                    let jt = j_stmt.borrow().instruction.target;
                    function.borrow_mut().remove_jump(jid.wrapping_add(1), jt);
                    if j_stmt.borrow().assignment.variables.is_empty() {
                        continue;
                    }
                    function.borrow_mut().remove_jump(jid, jid.wrapping_add(2));
                    do_merge = true;
                } else if j_ty == StatementType::Assignment {
                    do_merge = true;
                } else if j_ty == StatementType::Goto || j_ty == StatementType::Break {
                    let jid = j_stmt.borrow().instruction.id;
                    let jt = j_stmt.borrow().instruction.target;
                    function.borrow_mut().remove_jump(jid, jt);
                    continue;
                } else {
                    continue;
                }

                if do_merge {
                    // C++ falls through CONDITION(with vars) -> ASSIGNMENT:
                    // merge the slot scopes when they differ.
                    let j_vars = j_stmt.borrow().assignment.variables.clone();
                    let a_vars = a_stmt.borrow().assignment.variables.clone();
                    let jv = j_vars.last();
                    let av = a_vars.last();
                    if let (Some(jv), Some(av)) = (jv, av) {
                        let jss = jv.slot_scope;
                        let ass = av.slot_scope;
                        if !self.sc_same(function, &jss, &ass) {
                            // (*jCell)->usages += (*aCell)->usages; scope
                            // begin/end adjusted to the minimum/maximum.
                            let j_res = self.sc_live(function, &jss);
                            let a_res = self.sc_live(function, &ass);
                            if let (Some(jr), Some(ar)) = (j_res, a_res) {
                                let js = function.borrow().slot_scope_collector
                                    .scopes[jr.scope]
                                    .clone();
                                let as_ = function.borrow().slot_scope_collector
                                    .scopes[ar.scope]
                                    .clone();
                                let (au, ab, ae) = {
                                    let s = as_.borrow();
                                    (s.usages, s.scope_begin, s.scope_end)
                                };
                                let mut jm = js.borrow_mut();
                                jm.usages += au;
                                if jm.scope_begin < ab {
                                    jm.scope_begin = ab;
                                }
                                if jm.scope_end > ae {
                                    jm.scope_end = ae;
                                }
                            }
                            // C++ assumes non-null scope cells; guard anyway.
                            if let (Some(jr_ref), Some(ar_ref)) = (jss, ass) {
                                // *jCell = *aCell
                                if let Some(l) = jr_ref.link {
                                    function.borrow_mut().slot_scope_collector
                                        .slot_scopes[l] = ar_ref;
                                }
                                // if (jCell != aCell) remove_scope(...)
                                if jr_ref.link != ar_ref.link {
                                    function.borrow_mut().slot_scope_collector
                                        .remove_scope(jv.slot, jr_ref);
                                }
                            }
                        }
                    }
                }
            }

            // Move the assignment statement to position i and erase the
            // consumed statements (ast.cpp:2425-2431).
            let moved = block[assignment_index].unwrap();
            block[i] = Some(moved);
            {
                let label_from =
                    self.statements[block[index].unwrap()].borrow().instruction.label;
                let mut s = self.statements[moved].borrow_mut();
                s.ty = StatementType::Assignment;
                s.instruction.label = label_from;
            }
            {
                let idx_id = self.statements[block[index].unwrap()].borrow().instruction.id;
                let vars = self.statements[moved].borrow().assignment.variables.clone();
                if let Some(av) = vars.last() {
                    if let Some(res) = self.sc_live(function, &av.slot_scope) {
                        let sb = function.borrow().slot_scope_collector
                            .scopes[res.scope]
                            .borrow()
                            .scope_begin;
                        if sb >= idx_id {
                            self.statements[moved].borrow_mut().assignment
                                .forward_declaration = true;
                        }
                    }
                }
            }
            if index < i {
                block.splice(index..i, std::iter::empty());
            }
            i = index;
        }

        // ---- second loop (ast.cpp:2389-2505) ----
        let mut i = block.len();
        while i > 0 {
            i -= 1;
            let stmt_idx = block[i].unwrap();
            let stmt_ty = self.statements[stmt_idx].borrow().ty;

            match stmt_ty {
                StatementType::Condition => {
                    let target_label = {
                        let info = BlockInfo::new(block.as_slice(), i, previous_block);
                        self.get_label_from_next_statement(function, &info, true, false)
                    };
                    let mut target_index = INVALID_ID as usize;
                    let mut index = i;
                    while index > 0
                        && self.statements[block[index - 1].unwrap()].borrow().ty
                            == StatementType::Condition
                    {
                        index -= 1;
                    }

                    let mut j = index;
                    while j <= i {
                        let j_stmt = Rc::clone(&self.statements[block[j].unwrap()]);
                        let j_label = j_stmt.borrow().instruction.label;
                        if function.borrow().is_valid_label(j_label) {
                            let (front, back, l_target) = {
                                let l = &function.borrow().labels[j_label as usize];
                                (
                                    l.jump_ids.first().copied().unwrap_or(INVALID_ID),
                                    l.jump_ids.last().copied().unwrap_or(INVALID_ID),
                                    l.target,
                                )
                            };
                            let index_id =
                                self.statements[block[index].unwrap()].borrow().instruction.id;
                            if front < index_id || back > j_stmt.borrow().instruction.id {
                                index = j;
                                target_index = INVALID_ID as usize;
                            } else if j > 0
                                && j - 1 >= index
                                && self.statements[block[j - 1].unwrap()].borrow().instruction
                                    .target
                                    == l_target
                            {
                                let mut k = index;
                                while k < j {
                                    let ks = Rc::clone(&self.statements[block[k].unwrap()]);
                                    let kt = ks.borrow().instruction.target;
                                    let kid = ks.borrow().instruction.id;
                                    if !(kt > kid && kt <= j_stmt.borrow().instruction.id) {
                                        break;
                                    }
                                    if k != j - 1 {
                                        k += 1;
                                        continue;
                                    }
                                    index = j;
                                    target_index = INVALID_ID as usize;
                                    break;
                                }
                            }
                        }

                        let j_target = j_stmt.borrow().instruction.target;
                        let j_id = j_stmt.borrow().instruction.id;
                        let block_i_id =
                            self.statements[block[i].unwrap()].borrow().instruction.id;
                        let tl_target = if target_label != INVALID_ID {
                            function.borrow().labels[target_label as usize].target
                        } else {
                            INVALID_ID
                        };
                        if (target_label == INVALID_ID || j_target != tl_target)
                            && (j_target < j_id || j_target > block_i_id)
                        {
                            if target_index != INVALID_ID as usize {
                                if j_target
                                    == self.statements[block[target_index].unwrap()]
                                        .borrow()
                                        .instruction
                                        .target
                                {
                                    j += 1;
                                    continue;
                                }
                                index = target_index + 1;
                                j = target_index;
                                target_index = INVALID_ID as usize;
                                j += 1; // the for-loop's `j++`
                                continue;
                            }
                            target_index = j;
                        }
                        j += 1;
                    }

                    let (extended_target_label, builder_target_label) =
                        if target_index == INVALID_ID as usize {
                            (target_label, INVALID_ID)
                        } else {
                            (
                                function.borrow().get_label_from_id(
                                    self.statements[block[target_index].unwrap()]
                                        .borrow()
                                        .instruction
                                        .target,
                                ),
                                target_label,
                            )
                        };

                    let mut builder = ConditionBuilder::new(
                        BuilderType::Statement,
                        INVALID_ID,
                        builder_target_label,
                        extended_target_label,
                    );

                    let mut j = index;
                    while j <= i {
                        let j_stmt_idx = block[j].unwrap();
                        let j_stmt = Rc::clone(&self.statements[j_stmt_idx]);
                        if !j_stmt.borrow().assignment.variables.is_empty() {
                            eprintln!(
                                "Assertion failed: Failed to eliminate all test and copy conditions"
                            );
                        }
                        let node_type = ConditionBuilder::get_node_type(
                            j_stmt.borrow().instruction.ty,
                            j_stmt.borrow().condition.swapped,
                        );
                        let node_target = function
                            .borrow()
                            .get_label_from_id(j_stmt.borrow().instruction.target);
                        builder.add_node(
                            node_type,
                            j_stmt.borrow().instruction.label,
                            node_target,
                            ExpressionRef::Statement {
                                statement: j_stmt_idx,
                            },
                            false,
                        );
                        j += 1;
                    }

                    if std::env::var("LJDEC_DEBUG_COND").is_ok() {
                        eprintln!(
                            "[COND] second loop i={} index={} target_index={:?} tl={} extl={} btl={}",
                            i,
                            index,
                            if target_index == INVALID_ID as usize { None } else { Some(target_index) },
                            target_label,
                            extended_target_label,
                            builder_target_label
                        );
                        let mut jj = index;
                        while jj <= i {
                            let s = self.statements[block[jj].unwrap()].borrow();
                            eprintln!(
                                "[COND]   [{}] op={:?} id={} tgt={} lbl={} exprs={} vars={} swapped={}",
                                jj,
                                s.instruction.ty,
                                s.instruction.id,
                                s.instruction.target,
                                s.instruction.label,
                                s.assignment.expressions.len(),
                                s.assignment.variables.len(),
                                s.condition.swapped
                            );
                            jj += 1;
                        }
                        let fl = function.borrow();
                        for (li, l) in fl.labels.iter().enumerate() {
                            eprintln!("[COND]   label[{}] tgt={} jumps={:?}", li, l.target, l.jump_ids);
                        }
                        drop(fl);
                    }
                    let built = builder.build_condition(self);
                    let built = match built {
                        Some(b) => b,
                        None => {
                            eprintln!("Assertion failed: Failed to build condition");
                            if std::env::var("LJDEC_DEBUG_COND").is_ok() {
                                for (ni, n) in builder.condition_nodes.iter().enumerate() {
                                    let n = n.borrow();
                                    eprintln!(
                                        "[COND]   node[{:?}] ty={:?} nlbl={} tlbl={} tnode={:?} in={} inv={} alt={}",
                                        ni,
                                        n.ty,
                                        n.node_label,
                                        n.target_label,
                                        n.target_node,
                                        n.incoming_nodes,
                                        n.inverted,
                                        n.has_alternate_target
                                    );
                                }
                            }
                            continue;
                        }
                    };
                    {
                        let mut s = self.statements[block[i].unwrap()].borrow_mut();
                        s.assignment.expressions = vec![Some(built)];
                    }

                    for j in index..=i {
                        let s = self.statements[block[j].unwrap()].borrow();
                        function.borrow_mut().remove_jump(
                            s.instruction.id.wrapping_add(1),
                            s.instruction.target,
                        );
                    }

                    let ext_target = function
                        .borrow()
                        .labels
                        .get(extended_target_label as usize)
                        .map(|l| l.target)
                        .unwrap_or(INVALID_ID);
                    {
                        let mut s = self.statements[block[i].unwrap()].borrow_mut();
                        s.instruction.target = ext_target;
                    }
                    function.borrow_mut().add_jump(
                        self.statements[block[i].unwrap()].borrow().instruction.id,
                        ext_target,
                    );
                    {
                        let label_from =
                            self.statements[block[index].unwrap()].borrow().instruction.label;
                        let mut s = self.statements[block[i].unwrap()].borrow_mut();
                        s.instruction.label = label_from;
                    }
                    if index < i {
                        block.splice(index..i, std::iter::empty());
                    }
                    i = index;

                    // "TODO" block (ast.cpp:2474-2495): convert a FALSE
                    // constant JMP-condition into a goto pair.
                    if i > 0 {
                        let cur = Rc::clone(&self.statements[block[i].unwrap()]);
                        let last = cur
                            .borrow()
                            .assignment
                            .expressions
                            .last()
                            .copied()
                            .flatten();
                        let is_false_const = last
                            .map(|e| {
                                matches!(
                                    &self.expressions[e].borrow().data,
                                    ExpressionData::Constant(c) if c.ty == ConstantKind::False
                                )
                            })
                            .unwrap_or(false);
                        let prev = Rc::clone(&self.statements[block[i - 1].unwrap()]);
                        let prev_vars = prev.borrow().assignment.variables.clone();
                        let prev_last = prev
                            .borrow()
                            .assignment
                            .expressions
                            .last()
                            .copied()
                            .flatten();
                        let prev_ok = prev.borrow().ty == StatementType::Assignment
                            && prev_vars.len() == 1
                            && prev_vars[0].ty == VariableType::Slot
                            && prev.borrow().assignment.expressions.len() == 1
                            && prev_last
                                .map(|e| self.get_constant_type(e) != ConstantType::Invalid)
                                .unwrap_or(false);
                        if cur.borrow().instruction.ty == BC_OP::Jmp
                            && is_false_const
                            && !function
                                .borrow()
                                .is_valid_label(cur.borrow().instruction.label)
                            && prev_ok
                        {
                            let cid = cur.borrow().instruction.id;
                            let ctgt = cur.borrow().instruction.target;
                            function.borrow_mut().remove_jump(cid, ctgt);
                            self.statements[block[i].unwrap()].borrow_mut().assignment
                                .expressions
                                .clear();
                            self.statements[block[i].unwrap()].borrow_mut().ty =
                                StatementType::Goto;
                            let new_idx = self.new_statement(StatementType::Goto);
                            block.insert(i, Some(new_idx));
                            let ns_id = {
                                let ns = Rc::clone(&self.statements[new_idx]);
                                let mut ns = ns.borrow_mut();
                                ns.instruction.ty = BC_OP::Jmp;
                                let id = self.statements[block[i + 1].unwrap()]
                                    .borrow()
                                    .instruction
                                    .id;
                                ns.instruction.id = id;
                                id
                            };
                            self.statements[block[i + 1].unwrap()].borrow_mut().instruction.id +=
                                1;
                            let new_target =
                                self.statements[block[i + 1].unwrap()].borrow().instruction.id;
                            self.statements[new_idx].borrow_mut().instruction.target = new_target;
                            function.borrow_mut().add_jump(ns_id, new_target);
                            let s2 = Rc::clone(&self.statements[block[i + 1].unwrap()]);
                            let s2_id = s2.borrow().instruction.id;
                            let s2_target = s2.borrow().instruction.target;
                            function.borrow_mut().add_jump(s2_id, s2_target);
                            let lbl = function.borrow().get_label_from_id(s2_id);
                            s2.borrow_mut().instruction.label = lbl;
                        }
                    }
                }
                StatementType::NumericFor | StatementType::GenericFor => {
                    let fn_clone = Rc::clone(function);
                    let mut inner = self.statements[stmt_idx].borrow().block.clone();
                    self.eliminate_conditions(&fn_clone, &mut inner, None);
                    self.statements[stmt_idx].borrow_mut().block = inner;
                }
                StatementType::Loop | StatementType::Declaration => {
                    let fn_clone = Rc::clone(function);
                    let mut inner = self.statements[stmt_idx].borrow().block.clone();
                    {
                        let info = BlockInfo::new(block.as_slice(), i, previous_block);
                        self.eliminate_conditions(&fn_clone, &mut inner, Some(&info));
                    }
                    self.statements[stmt_idx].borrow_mut().block = inner;
                }
                _ => {}
            }
        }

        let fn_clone = Rc::clone(function);
        self.build_multi_assignment(&fn_clone, block);
    }

    /// C++'s repeated TABLE_INDEX variable check used by
    /// `build_multi_assignment`: the table must be a slot variable and the
    /// table index must be a constant or a slot variable.
    fn var_table_index_ok(&self, v: &Variable) -> bool {
        let table_ok = v
            .table
            .map(|t| {
                matches!(
                    &self.expressions[t].borrow().data,
                    ExpressionData::Variable(tv) if tv.ty == VariableType::Slot
                )
            })
            .unwrap_or(false);
        if !table_ok {
            return false;
        }
        match v.table_index {
            Some(ti) => {
                if self.get_constant_type(ti) != ConstantType::Invalid {
                    return true;
                }
                matches!(
                    &self.expressions[ti].borrow().data,
                    ExpressionData::Variable(iv) if iv.ty == VariableType::Slot
                )
            }
            None => false,
        }
    }

    /// C++ `build_multi_assignment`'s FUNCTION_CALL case body, also executed
    /// via fallthrough from an ASSIGNMENT with fewer than 2 variables
    /// (ast.cpp:2554-2673). Returns `(new_i, run_tail, skip_all)`; `skip_all`
    /// mirrors the C++ `continue` out of the switch (tail loops skipped,
    /// next `i`).
    #[allow(clippy::type_complexity)]
    fn bma_function_call_case(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &mut Vec<Option<usize>>,
        mut i: usize,
        stmt_idx: usize,
        stmt_ty: StatementType,
    ) -> (usize, bool, bool) {
        let stmt = Rc::clone(&self.statements[stmt_idx]);
        let mut index = i;

        let stmt_vars0 = stmt.borrow().assignment.variables.clone();
        let enters_while = stmt_ty == StatementType::FunctionCall
            || (stmt_vars0.last().map(|v| v.ty) == Some(VariableType::Slot)
                && self.sc_usages(function, &stmt_vars0.last().and_then(|v| v.slot_scope)) == 0
                && !stmt.borrow().assignment.forward_declaration);
        if enters_while {
            while index > 0 {
                let cur_label =
                    self.statements[block[index].unwrap()].borrow().instruction.label;
                let p = Rc::clone(&self.statements[block[index - 1].unwrap()]);
                let p_vars = p.borrow().assignment.variables.clone();
                let ok = !function.borrow().is_valid_label(cur_label)
                    && p.borrow().ty == StatementType::Assignment
                    && p_vars.len() == 1
                    && p_vars[0].ty == VariableType::Slot
                    && self.sc_usages(function, &p_vars[0].slot_scope) == 0
                    && !p.borrow().assignment.forward_declaration;
                if !ok {
                    break;
                }
                index -= 1;
            }
        }

        let mut run_tail = false;
        if index > 0 && i + 1 < block.len() {
            let in_label = self.statements[block[index].unwrap()].borrow().instruction.label;
            let i1_label = self.statements[block[i + 1].unwrap()].borrow().instruction.label;
            let pm1 = Rc::clone(&self.statements[block[index - 1].unwrap()]);
            let pm1_vars = pm1.borrow().assignment.variables.clone();
            let b1 = Rc::clone(&self.statements[block[i + 1].unwrap()]);
            let b1_vars = b1.borrow().assignment.variables.clone();
            let b1_last = b1
                .borrow()
                .assignment
                .expressions
                .last()
                .copied()
                .flatten();
            let b1_var = b1_last.and_then(|e| match &self.expressions[e].borrow().data {
                ExpressionData::Variable(v) => Some(v.clone()),
                _ => None,
            });
            let big_ok = !function.borrow().is_valid_label(in_label)
                && !function.borrow().is_valid_label(i1_label)
                && pm1.borrow().ty == StatementType::Assignment
                && pm1_vars.len() == 1
                && pm1_vars[0].ty == VariableType::Slot
                && self.sc_usages(function, &pm1_vars[0].slot_scope) == 1
                && b1.borrow().ty == StatementType::Assignment
                && b1_vars.len() == 1
                && (b1_vars[0].ty != VariableType::TableIndex
                    || self.var_table_index_ok(&b1_vars[0]))
                && b1.borrow().assignment.expressions.len() == 1
                && b1_var
                    .as_ref()
                    .map(|v| v.ty == VariableType::Slot)
                    .unwrap_or(false)
                && {
                    let expr_scope = b1_var.as_ref().and_then(|v| v.slot_scope);
                    self.sc_same(function, &expr_scope, &pm1_vars[0].slot_scope)
                };
            if big_ok {
                if stmt_ty == StatementType::Assignment {
                    let last_var = stmt.borrow().assignment.variables.last().cloned();
                    match last_var {
                        Some(v) if v.ty == VariableType::Slot => {
                            if self.sc_usages(function, &v.slot_scope) == 0
                                && !stmt.borrow().assignment.forward_declaration
                            {
                                if let Some(sr) = v.slot_scope {
                                    function.borrow_mut().slot_scope_collector
                                        .remove_scope(v.slot, sr);
                                }
                                self.statements[stmt_idx].borrow_mut().assignment
                                    .variables
                                    .clear();
                            }
                        }
                        Some(v) if v.ty == VariableType::TableIndex => {
                            if index == i {
                                let table_ok = v.table.map(|t| {
                                    matches!(&self.expressions[t].borrow().data,
                                        ExpressionData::Variable(tv)
                                            if tv.ty == VariableType::Slot)
                                }).unwrap_or(false);
                                let idx_ok = match v.table_index {
                                    Some(ti) => {
                                        self.get_constant_type(ti) != ConstantType::Invalid
                                            || matches!(
                                                &self.expressions[ti].borrow().data,
                                                ExpressionData::Variable(iv)
                                                    if iv.ty == VariableType::Slot)
                                    }
                                    None => false,
                                };
                                if !table_ok || !idx_ok {
                                    // C++ `continue`: skip everything.
                                    return (i, false, true);
                                }
                            }
                        }
                        _ => {}
                    }
                } else {
                    self.statements[stmt_idx].borrow_mut().ty = StatementType::Assignment;
                }

                while i != index {
                    i -= 1;
                    let mv = Rc::clone(&self.statements[block[i].unwrap()]);
                    let mv_vars = mv.borrow().assignment.variables.clone();
                    if let Some(v) = mv_vars.last() {
                        if let Some(sr) = v.slot_scope {
                            function.borrow_mut().slot_scope_collector
                                .remove_scope(v.slot, sr);
                        }
                    }
                    let moved_expr = mv
                        .borrow()
                        .assignment
                        .expressions
                        .last()
                        .copied()
                        .flatten();
                    let tgt = Rc::clone(&self.statements[block[i + 1].unwrap()]);
                    if let Some(me) = moved_expr {
                        tgt.borrow_mut().assignment.expressions.insert(0, Some(me));
                    }
                    block.remove(i);
                }
                run_tail = true;
            }
        }

        if !run_tail && stmt_ty == StatementType::FunctionCall {
            // VARARG elimination (ast.cpp:2660-2672)
            let last = stmt
                .borrow()
                .assignment
                .expressions
                .last()
                .copied()
                .flatten();
            let is_vararg = last
                .map(|e| self.expressions[e].borrow().ty == ExpressionType::Vararg)
                .unwrap_or(false);
            if is_vararg {
                let ok = i > 0
                    && !function
                        .borrow()
                        .is_valid_label(stmt.borrow().instruction.label)
                    && self.statements[block[i - 1].unwrap()].borrow().ty
                        == StatementType::Assignment
                    && self.statements[block[i - 1].unwrap()].borrow().assignment
                        .variables
                        .len()
                        == 1;
                if ok {
                    let prev = Rc::clone(&self.statements[block[i - 1].unwrap()]);
                    if let Some(l) = last {
                        prev.borrow_mut().assignment.expressions.push(Some(l));
                    }
                    block.remove(i);
                    i -= 1;
                } else {
                    eprintln!(
                        "Assertion failed: Unable to eliminate vararg with zero returns"
                    );
                }
            }
        }

        (i, run_tail, false)
    }

    /// Port of `build_multi_assignment` (ast.cpp:2508-2694).
    fn build_multi_assignment(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &mut Vec<Option<usize>>,
    ) {
        let mut i = block.len();
        while i > 0 {
            i -= 1;
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            let stmt_ty = stmt.borrow().ty;
            // Whether to run the tail loops (C++ `break` out of the switch);
            // everything else hits `default: continue`.
            let mut run_tail = false;

            match stmt_ty {
                StatementType::Assignment => {
                    let vars = stmt.borrow().assignment.variables.clone();
                    if vars.len() >= 2 {
                        if i + vars.len() >= block.len() {
                            continue;
                        }
                        let mut is_multi = true;
                        for jj in (0..vars.len()).rev() {
                            let idx = i + vars.len() - jj;
                            let nx = Rc::clone(&self.statements[block[idx].unwrap()]);
                            let nx_vars = nx.borrow().assignment.variables.clone();
                            let nx_last = nx
                                .borrow()
                                .assignment
                                .expressions
                                .last()
                                .copied()
                                .flatten();
                            let expr_var = nx_last.and_then(|e| {
                                match &self.expressions[e].borrow().data {
                                    ExpressionData::Variable(v) => Some(v.clone()),
                                    _ => None,
                                }
                            });
                            let ok = self.sc_usages(function, &vars[jj].slot_scope) == 1
                                && !function
                                    .borrow()
                                    .is_valid_label(nx.borrow().instruction.label)
                                && nx.borrow().ty == StatementType::Assignment
                                && nx_vars.len() == 1
                                && (nx_vars[0].ty != VariableType::TableIndex
                                    || self.var_table_index_ok(&nx_vars[0]))
                                && nx.borrow().assignment.expressions.len() == 1
                                && expr_var
                                    .as_ref()
                                    .map(|v| v.ty == VariableType::Slot)
                                    .unwrap_or(false)
                                && {
                                    let expr_scope =
                                        expr_var.as_ref().and_then(|v| v.slot_scope);
                                    self.sc_same(function, &expr_scope, &vars[jj].slot_scope)
                                };
                            if !ok {
                                is_multi = false;
                                break;
                            }
                        }
                        if !is_multi {
                            continue;
                        }
                        for jj in (0..vars.len()).rev() {
                            let old =
                                self.statements[stmt_idx].borrow().assignment.variables[jj]
                                    .clone();
                            if let Some(sr) = old.slot_scope {
                                function.borrow_mut().slot_scope_collector
                                    .remove_scope(old.slot, sr);
                            }
                            let nx = Rc::clone(&self.statements[block[i + 1].unwrap()]);
                            let nv = nx.borrow().assignment.variables.last().cloned();
                            if let Some(nv) = nv {
                                self.statements[stmt_idx].borrow_mut().assignment
                                    .variables[jj] = nv;
                            }
                            block.remove(i + 1);
                        }
                        run_tail = true;
                    } else {
                        // Fallthrough into the FUNCTION_CALL case body.
                        let (new_i, rt, skip) =
                            self.bma_function_call_case(function, block, i, stmt_idx, stmt_ty);
                        i = new_i;
                        if skip {
                            continue;
                        }
                        run_tail = rt;
                    }
                }
                StatementType::FunctionCall => {
                    let (new_i, rt, skip) =
                        self.bma_function_call_case(function, block, i, stmt_idx, stmt_ty);
                    i = new_i;
                    if skip {
                        continue;
                    }
                    run_tail = rt;
                }
                _ => {
                    // default: continue
                    continue;
                }
            }

            if !run_tail {
                continue;
            }

            // Tail loop 1 (ast.cpp:2675-2704): absorb the previous single
            // assignment and the following one into block[i].
            loop {
                if i == 0 || i + 1 >= block.len() {
                    break;
                }
                let cur = Rc::clone(&self.statements[block[i].unwrap()]);
                let pm1 = Rc::clone(&self.statements[block[i - 1].unwrap()]);
                let p1 = Rc::clone(&self.statements[block[i + 1].unwrap()]);
                let pm1_vars = pm1.borrow().assignment.variables.clone();
                let p1_vars = p1.borrow().assignment.variables.clone();
                let p1_last = p1
                    .borrow()
                    .assignment
                    .expressions
                    .last()
                    .copied()
                    .flatten();
                let p1_var = p1_last.and_then(|e| match &self.expressions[e].borrow().data {
                    ExpressionData::Variable(v) => Some(v.clone()),
                    _ => None,
                });
                let ok = !function.borrow().is_valid_label(cur.borrow().instruction.label)
                    && !function.borrow().is_valid_label(p1.borrow().instruction.label)
                    && pm1.borrow().ty == StatementType::Assignment
                    && pm1_vars.len() == 1
                    && pm1_vars[0].ty == VariableType::Slot
                    && self.sc_usages(function, &pm1_vars[0].slot_scope) == 1
                    && p1.borrow().ty == StatementType::Assignment
                    && p1_vars.len() == 1
                    && (p1_vars[0].ty != VariableType::TableIndex
                        || self.var_table_index_ok(&p1_vars[0]))
                    && p1.borrow().assignment.expressions.len() == 1
                    && p1_var
                        .as_ref()
                        .map(|v| v.ty == VariableType::Slot)
                        .unwrap_or(false)
                    && {
                        let expr_scope = p1_var.as_ref().and_then(|v| v.slot_scope);
                        self.sc_same(function, &expr_scope, &pm1_vars[0].slot_scope)
                    };
                if !ok {
                    break;
                }
                if let Some(sr) = pm1_vars[0].slot_scope {
                    function.borrow_mut().slot_scope_collector
                        .remove_scope(pm1_vars[0].slot, sr);
                }
                let pm1_expr = pm1
                    .borrow()
                    .assignment
                    .expressions
                    .last()
                    .copied()
                    .flatten();
                if let Some(pe) = pm1_expr {
                    self.statements[block[i].unwrap()].borrow_mut().assignment
                        .expressions
                        .insert(0, Some(pe));
                }
                let p1_var_clone = p1.borrow().assignment.variables.last().cloned();
                if let Some(pv) = p1_var_clone {
                    self.statements[block[i].unwrap()].borrow_mut().assignment
                        .variables
                        .insert(0, pv);
                }
                self.statements[block[i].unwrap()].borrow_mut().instruction.label =
                    pm1.borrow().instruction.label;
                block.remove(i - 1);
                block.remove(i);
                i -= 1;
            }

            // Tail loop 2 (ast.cpp:2706-2737): fold the previous assignment's
            // expression into table-index/table members of block[i]. The loop
            // condition is `j-- && i && !valid_label(block[i].label) && ...`,
            // re-evaluated against the (possibly shifted) block each round.
            let mut j = self.statements[block[i].unwrap()].borrow().assignment.variables.len();
            loop {
                if j == 0 {
                    break;
                }
                j -= 1;
                if i == 0 {
                    break;
                }
                let cur = Rc::clone(&self.statements[block[i].unwrap()]);
                if function
                    .borrow()
                    .is_valid_label(cur.borrow().instruction.label)
                {
                    break;
                }
                let pm1 = Rc::clone(&self.statements[block[i - 1].unwrap()]);
                let pm1_vars = pm1.borrow().assignment.variables.clone();
                let cond_ok = pm1.borrow().ty == StatementType::Assignment
                    && pm1_vars.len() == 1
                    && pm1_vars[0].ty == VariableType::Slot
                    && self.sc_usages(function, &pm1_vars[0].slot_scope) == 1;
                if !cond_ok {
                    break;
                }
                let cur_vars = self.statements[block[i].unwrap()].borrow().assignment.variables.clone();
                let Some(cv) = cur_vars.get(j).cloned() else { continue };
                if cv.ty != VariableType::TableIndex {
                    continue;
                }
                let pm1_expr = pm1
                    .borrow()
                    .assignment
                    .expressions
                    .last()
                    .copied()
                    .flatten();
                let ti_match = cv.table_index.map(|ti| {
                    match &self.expressions[ti].borrow().data {
                        ExpressionData::Variable(v) => {
                            v.ty == VariableType::Slot
                                && self.sc_same(function, &v.slot_scope, &pm1_vars[0].slot_scope)
                        }
                        _ => false,
                    }
                }).unwrap_or(false);
                if ti_match {
                    if let Some(sr) = pm1_vars[0].slot_scope {
                        function.borrow_mut().slot_scope_collector
                            .remove_scope(pm1_vars[0].slot, sr);
                    }
                    self.statements[block[i].unwrap()].borrow_mut().assignment.variables[j]
                        .table_index = pm1_expr;
                    self.statements[block[i].unwrap()].borrow_mut().instruction.label =
                        pm1.borrow().instruction.label;
                    i -= 1;
                    block.remove(i);
                    // C++ does `j++` before `continue`; the loop condition's
                    // `j--` then cancels it, re-testing the same j against the
                    // (now shifted) block[i].
                    j += 1;
                    continue;
                }
                let tbl_match = cv.table.map(|t| {
                    match &self.expressions[t].borrow().data {
                        ExpressionData::Variable(v) => {
                            self.sc_same(function, &v.slot_scope, &pm1_vars[0].slot_scope)
                        }
                        _ => false,
                    }
                }).unwrap_or(false);
                if tbl_match {
                    if let Some(sr) = pm1_vars[0].slot_scope {
                        function.borrow_mut().slot_scope_collector
                            .remove_scope(pm1_vars[0].slot, sr);
                    }
                    self.statements[block[i].unwrap()].borrow_mut().assignment.variables[j]
                        .table = pm1_expr;
                    self.statements[block[i].unwrap()].borrow_mut().instruction.label =
                        pm1.borrow().instruction.label;
                    i -= 1;
                    block.remove(i);
                }
            }
        }
    }
    /// Port of `build_if_statements_from_map`.
    fn build_if_statements_from_map(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &mut Vec<Option<usize>>,
        previous_block: Option<&BlockInfo>,
        offset_map: &mut HashMap<usize, usize>,
    ) {
        let mut i = 0;
        while i < block.len() {
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            let stmt_ty = stmt.borrow().ty;

            let is_goto_in_map =
                stmt_ty == StatementType::Goto && offset_map.contains_key(&stmt_idx);
            let is_condition = stmt_ty == StatementType::Condition;

            if !is_goto_in_map && !is_condition {
                // C++ ast.cpp:2740-2748: nested blocks are processed by
                // `build_if_statements`.
                match stmt_ty {
                    StatementType::NumericFor | StatementType::GenericFor => {
                        let fn_clone = Rc::clone(function);
                        let mut inner = stmt.borrow().block.clone();
                        self.build_if_statements(&fn_clone, &mut inner, None);
                        stmt.borrow_mut().block = inner;
                    }
                    StatementType::Loop | StatementType::Declaration => {
                        let fn_clone = Rc::clone(function);
                        let mut inner = stmt.borrow().block.clone();
                        let info =
                            BlockInfo::new(block.as_slice(), i, previous_block);
                        self.build_if_statements(&fn_clone, &mut inner, Some(&info));
                        stmt.borrow_mut().block = inner;
                    }
                    _ => {}
                }
                i += 1;
                continue;
            }

            let id = stmt.borrow().instruction.id;
            let target = stmt.borrow().instruction.target;
            function.borrow_mut().remove_jump(id, target);

            // C++ uses `offsetMap[block[i]]`, default-constructing 0 for
            // missing entries.
            let offset = offset_map.get(&stmt_idx).copied().unwrap_or(0);
            let mut index = i + offset;

            if is_goto_in_map && self.statements[stmt_idx].borrow().instruction.ty == BC_OP::Jmp {
                let mut s = self.statements[stmt_idx].borrow_mut();
                s.ty = StatementType::Empty;
                drop(s);
                i += 1;
                index += 1; // C++ ast.cpp:2710
                let new_goto = self.new_statement(StatementType::Goto);
                block.insert(i, Some(new_goto));
                self.statements[new_goto].borrow_mut().instruction.id =
                    self.statements[block[i - 1].unwrap()].borrow().instruction.id;
                self.statements[block[i - 1].unwrap()]
                    .borrow_mut()
                    .instruction
                    .id = INVALID_ID;
            }

            // C++ inserts/erases `[i + 1, index + 1)`; a reversed range yields
            // an empty block there.
            let range: Vec<Option<usize>> = if i + 1 <= index && index < block.len() {
                block.splice(i + 1..=index, Vec::new()).collect()
            } else {
                Vec::new()
            };
            let mut s = self.statements[stmt_idx].borrow_mut();
            s.block = range;
            drop(s);

            if is_condition {
                let block_clone = self.statements[stmt_idx].borrow().block.clone();
                if let Some(last) = block_clone.last().copied() {
                    if let Some(last_idx) = last {
                        let last_stmt_ty = self.statements[last_idx].borrow().ty;
                        let last_instr_ty = self.statements[last_idx].borrow().instruction.ty;
                        if last_stmt_ty == StatementType::Goto
                            && last_instr_ty != BC_OP::Loop
                        {
                            // C++: `index = offsetMap[block[i]->block.back()] + i`
                            // (missing entries default to 0).
                            let else_offset = offset_map.get(&last_idx).copied().unwrap_or(0);
                            let else_index = i + else_offset;
                            let else_stmt = self.new_statement(StatementType::Else);
                            block.insert(i + 1, Some(else_stmt));
                            if i + 2 <= else_index + 1 {
                                let else_range: Vec<Option<usize>> = block
                                    .splice(i + 2..=else_index + 1, Vec::new())
                                    .collect();
                                self.statements[else_stmt].borrow_mut().block = else_range;
                            }
                            let last_id = self.statements[last_idx].borrow().instruction.id;
                            let last_target = self.statements[last_idx].borrow().instruction.target;
                            function.borrow_mut().remove_jump(last_id, last_target);
                            self.statements[last_idx].borrow_mut().ty = StatementType::Empty;

                            let fn_clone = Rc::clone(function);
                            let mut inner =
                                self.statements[else_stmt].borrow().block.clone();
                            let info =
                                BlockInfo::new(block.as_slice(), i + 1, previous_block);
                            self.build_if_statements_from_map(
                                &fn_clone,
                                &mut inner,
                                Some(&info),
                                offset_map,
                            );
                            self.statements[else_stmt].borrow_mut().block = inner;
                        }
                    }
                }
            }

            if is_goto_in_map {
                let prim = self.new_primitive(1);
                self.statements[stmt_idx].borrow_mut().assignment.expressions.push(Some(prim));
            }

            self.statements[stmt_idx].borrow_mut().ty = StatementType::If;

            let fn_clone = Rc::clone(function);
            let mut inner = self.statements[stmt_idx].borrow().block.clone();
            let info = BlockInfo::new(block.as_slice(), i, previous_block);
            self.build_if_statements_from_map(
                &fn_clone,
                &mut inner,
                Some(&info),
                offset_map,
            );
            self.statements[stmt_idx].borrow_mut().block = inner;

            i += 1;
        }
    }

    /// Port of `build_if_statements`.
    fn build_if_statements(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &mut Vec<Option<usize>>,
        previous_block: Option<&BlockInfo>,
    ) {
        let mut indexes: Vec<usize> = Vec::new();
        let mut offset_map: HashMap<usize, usize> = HashMap::new();

        let mut i = 0;
        while i < block.len() {
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            let stmt_ty = stmt.borrow().ty;

            if !indexes.is_empty()
                && (i == *indexes.last().unwrap() || stmt_ty != StatementType::Condition)
            {
                let info = BlockInfo::new(block.as_slice(), i, previous_block);
                let target_label =
                    self.get_label_from_next_statement(function, &info, false, false);
                let mut tl = target_label;
                let last_stmt =
                    &self.statements[block[*indexes.last().unwrap()].unwrap()];
                let last_target = last_stmt.borrow().instruction.target;
                if tl == INVALID_ID
                    || function
                        .borrow()
                        .labels[tl as usize]
                        .target
                        != last_target
                {
                    tl = self.get_label_from_next_statement(function, &info, true, false);
                }

                if tl != INVALID_ID
                    && function
                        .borrow()
                        .labels[tl as usize]
                        .target
                        == last_target
                {
                    let last_ty = last_stmt.borrow().ty;
                    let offset = if last_ty == StatementType::Condition {
                        2
                    } else {
                        1
                    };
                    let valid = self.is_valid_block(
                        function,
                        &info,
                        last_stmt.borrow().instruction.id + offset as u32,
                    );

                    if valid {
                        let last_idx = *indexes.last().unwrap();
                        offset_map.insert(block[last_idx].unwrap(), i - last_idx);

                        if i - last_idx > 0
                            && last_ty == StatementType::Condition
                            && stmt_ty == StatementType::Goto
                            && stmt.borrow().instruction.ty != BC_OP::Loop
                        {
                            function.borrow_mut().remove_jump(
                                last_stmt.borrow().instruction.id,
                                last_stmt.borrow().instruction.target,
                            );
                            indexes.push(i);
                            continue;
                        }

                        // C++ ast.cpp:2860-2863: after popping, `add_jump`
                        // re-adds the jump of the *previous* index (the
                        // condition whose jump was removed above).
                        if indexes.len() >= 2 {
                            if let Some(prev_last) = indexes.get(indexes.len() - 2) {
                                let prev_idx = block[*prev_last].unwrap();
                                if offset_map.contains_key(&prev_idx) {
                                    indexes.pop();
                                    let prev_stmt =
                                        self.statements[prev_idx].borrow();
                                    function.borrow_mut().add_jump(
                                        prev_stmt.instruction.id,
                                        prev_stmt.instruction.target,
                                    );
                                }
                            }
                        }

                        indexes.pop();
                        i -= 1;
                        i += 1;
                        continue;
                    }
                }

                if i == *indexes.last().unwrap() {
                    i += 1;
                    continue;
                }
            }

            match stmt_ty {
                StatementType::Goto => {
                    if stmt.borrow().instruction.ty == BC_OP::Loop {
                        i += 1;
                        continue;
                    }
                    if offset_map.contains_key(&stmt_idx) {
                        i += 1;
                        continue;
                    }
                    indexes.push(i);
                    // C++ `i--` wraps at 0 (uint32_t); the loop's `i++` then
                    // re-processes position 0 where the head check advances.
                    i = i.wrapping_sub(1);
                }
                StatementType::Condition => {
                    if offset_map.contains_key(&stmt_idx) {
                        i += 1;
                        continue;
                    }
                    indexes.push(i);
                    i = i.wrapping_sub(1);
                }
                _ => {}
            }
            i = i.wrapping_add(1);
        }

        if indexes.len() == 1
            && self.statements[block[*indexes.last().unwrap()].unwrap()]
                .borrow()
                .ty
                == StatementType::Goto
            && *indexes.last().unwrap() == block.len() - 1
        {
            if let Some(pb) = previous_block {
                if self.statements[pb.block[pb.index].unwrap()].borrow().ty
                    == StatementType::Loop
                {
                    indexes.pop();
                }
            }
        }

        if indexes.is_empty() {
            let fn_clone = Rc::clone(function);
            self.build_if_statements_from_map(
                &fn_clone,
                block,
                previous_block,
                &mut offset_map,
            );
            return;
        }

        for idx in (0..indexes.len()).rev() {
            if offset_map.contains_key(&block[indexes[idx]].unwrap()) {
                let s = &self.statements[block[indexes[idx]].unwrap()];
                function.borrow_mut().add_jump(
                    s.borrow().instruction.id,
                    s.borrow().instruction.target,
                );
            }
        }

        let mut i = block.len();
        while i > 0 {
            i -= 1;
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);

            if stmt.borrow().ty == StatementType::Condition {
                {
                    let mut s = stmt.borrow_mut();
                    s.ty = StatementType::If;
                }

                // C++ ast.cpp:2901-2908: `for (index = i; index < block.size();
                // index++)` — the scan walks forward, incrementing `index`.
                let (stmt_target, stmt_id) = {
                    let t = stmt.borrow();
                    (t.instruction.target, t.instruction.id)
                };
                let mut target_label = INVALID_ID;
                let mut index = i;
                while index < block.len() {
                    let info = BlockInfo::new(block.as_slice(), index, previous_block);
                    let mut tl =
                        self.get_label_from_next_statement(function, &info, false, false);
                    if tl == INVALID_ID
                        || function.borrow().labels[tl as usize].target != stmt_target
                    {
                        tl = self.get_label_from_next_statement(function, &info, true, false);
                    }
                    if tl == INVALID_ID {
                        index += 1;
                        continue;
                    }
                    if function.borrow().labels[tl as usize].target == stmt_target
                        && self.is_valid_block(function, &info, stmt_id + 2)
                    {
                        target_label = tl;
                        break;
                    }
                    index += 1;
                }

                crate::error::assert(
                    target_label != INVALID_ID,
                    "Failed to build if statement",
                    self.bytecode.file_path.clone(),
                    crate::DEBUG_INFO!(),
                )
                .ok();

                let range: Vec<Option<usize>> = if i + 1 <= index && index < block.len() {
                    block.splice(i + 1..=index, Vec::new()).collect()
                } else {
                    Vec::new()
                };
                let mut s = stmt.borrow_mut();
                s.block = range;
                let target = s.instruction.target;
                let id = s.instruction.id;
                drop(s);
                function.borrow_mut().remove_jump(id, target);

                let fn_clone = Rc::clone(function);
                let mut inner = self.statements[stmt_idx].borrow().block.clone();
                let info = BlockInfo::new(block.as_slice(), i, previous_block);
                self.build_else_statements(&fn_clone, &mut inner, Some(&info));
                self.statements[stmt_idx].borrow_mut().block = inner;
            } else {
                let else_ty = stmt.borrow().ty;
                match else_ty {
                    StatementType::NumericFor | StatementType::GenericFor => {
                        let fn_clone = Rc::clone(function);
                        let mut inner = self.statements[stmt_idx].borrow().block.clone();
                        self.build_if_statements(&fn_clone, &mut inner, None);
                        self.statements[stmt_idx].borrow_mut().block = inner;
                    }
                    StatementType::Loop | StatementType::Declaration => {
                        let fn_clone = Rc::clone(function);
                        let mut inner = self.statements[stmt_idx].borrow().block.clone();
                        let info = BlockInfo::new(block.as_slice(), i, previous_block);
                        self.build_if_statements(&fn_clone, &mut inner, Some(&info));
                        self.statements[stmt_idx].borrow_mut().block = inner;
                    }
                    _ => {}
                }
            }
        }

        let fn_clone = Rc::clone(function);
        self.build_else_statements(&fn_clone, block, previous_block);
        let fn_clone2 = Rc::clone(function);
        self.build_if_false_statements(&fn_clone2, block, previous_block);
    }

    /// Port of `build_else_statements` (the C++ lambda of the same name,
    /// ast.cpp:2792-2830).
    fn build_else_statements(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &mut Vec<Option<usize>>,
        previous_block: Option<&BlockInfo>,
    ) {
        let mut i = block.len();
        while i > 0 {
            i -= 1;
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            if stmt.borrow().ty != StatementType::If {
                continue;
            }

            let block_clone = stmt.borrow().block.clone();
            if let Some(last) = block_clone.last().copied() {
                if let Some(last_idx) = last {
                    let last_stmt = &self.statements[last_idx];
                    if last_stmt.borrow().ty == StatementType::Goto
                        && last_stmt.borrow().instruction.ty != BC_OP::Loop
                    {
                        let back_target = last_stmt.borrow().instruction.target;
                        let back_id = last_stmt.borrow().instruction.id;
                        // C++ ast.cpp:2804-2811: forward scan, `index` increments.
                        let mut target_label = INVALID_ID;
                        let mut index = i;
                        while index < block.len() {
                            let info =
                                BlockInfo::new(block.as_slice(), index, previous_block);
                            let mut tl = self.get_label_from_next_statement(
                                function, &info, false, false,
                            );
                            if tl == INVALID_ID
                                || function
                                    .borrow()
                                    .labels[tl as usize]
                                    .target
                                    != back_target
                            {
                                tl = self.get_label_from_next_statement(
                                    function, &info, true, false,
                                );
                            }
                            if tl == INVALID_ID {
                                index += 1;
                                continue;
                            }
                            if function.borrow().labels[tl as usize].target == back_target
                                && self.is_valid_block(function, &info, back_id + 1)
                            {
                                target_label = tl;
                                break;
                            }
                            index += 1;
                        }

                        if target_label != INVALID_ID {
                            let last_id = self.statements[last_idx].borrow().instruction.id;
                            let last_target = self.statements[last_idx].borrow().instruction.target;
                            let else_stmt = self.new_statement(StatementType::Else);
                            block.insert(i + 1, Some(else_stmt));
                            if i + 2 <= index + 1 && index + 1 < block.len() {
                                let else_range: Vec<Option<usize>> = block
                                    .splice(i + 2..=index + 1, Vec::new())
                                    .collect();
                                self.statements[else_stmt].borrow_mut().block = else_range;
                            }
                            function.borrow_mut().remove_jump(last_id, last_target);
                            self.statements[last_idx].borrow_mut().ty = StatementType::Empty;

                            let fn_clone = Rc::clone(function);
                            let mut inner =
                                self.statements[else_stmt].borrow().block.clone();
                            let info =
                                BlockInfo::new(block.as_slice(), i + 1, previous_block);
                            self.build_if_false_statements(
                                &fn_clone,
                                &mut inner,
                                Some(&info),
                            );
                            self.statements[else_stmt].borrow_mut().block = inner;
                            let fn_clone2 = Rc::clone(function);
                            let mut inner2 = self.statements[stmt_idx].borrow().block.clone();
                            self.build_if_false_statements(&fn_clone2, &mut inner2, None);
                            self.statements[stmt_idx].borrow_mut().block = inner2;
                            continue;
                        }
                    }
                }
            }

            let fn_clone = Rc::clone(function);
            let mut inner = self.statements[stmt_idx].borrow().block.clone();
            let info = BlockInfo::new(block.as_slice(), i, previous_block);
            self.build_if_false_statements(&fn_clone, &mut inner, Some(&info));
            self.statements[stmt_idx].borrow_mut().block = inner;
        }
    }

    /// Port of `build_if_false_statements` (the C++ lambda of the same name,
    /// ast.cpp:2754-2790).
    fn build_if_false_statements(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &mut Vec<Option<usize>>,
        previous_block: Option<&BlockInfo>,
    ) {
        let mut i = block.len();
        while i > 0 {
            i -= 1;
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            if stmt.borrow().ty != StatementType::Goto
                || stmt.borrow().instruction.ty == BC_OP::Loop
            {
                continue;
            }

            let goto_target = stmt.borrow().instruction.target;
            let goto_id = stmt.borrow().instruction.id;
            let is_jmp = stmt.borrow().instruction.ty == BC_OP::Jmp;

            // C++ ast.cpp:2762-2769: forward scan, `index` increments.
            let mut target_label = INVALID_ID;
            let mut index = i;
            while index < block.len() {
                let info = BlockInfo::new(block.as_slice(), index, previous_block);
                let mut tl =
                    self.get_label_from_next_statement(function, &info, false, false);
                if tl == INVALID_ID
                    || function.borrow().labels[tl as usize].target != goto_target
                {
                    tl = self.get_label_from_next_statement(function, &info, true, false);
                }
                if tl == INVALID_ID {
                    index += 1;
                    continue;
                }
                if function.borrow().labels[tl as usize].target == goto_target
                    && self.is_valid_block(function, &info, goto_id + 1)
                {
                    target_label = tl;
                    break;
                }
                index += 1;
            }

            if target_label == INVALID_ID {
                continue;
            }

            function.borrow_mut().remove_jump(goto_id, goto_target);

            // The statement receiving the primitive + block range: the new IF
            // (C++ ast.cpp:2774-2783 inserts one after the emptied GOTO).
            let target_stmt;
            if is_jmp {
                self.statements[stmt_idx].borrow_mut().ty = StatementType::Empty;
                i += 1;
                index += 1; // C++ ast.cpp:2777
                let new_if = self.new_statement(StatementType::If);
                block.insert(i, Some(new_if));
                self.statements[new_if].borrow_mut().instruction.id =
                    self.statements[block[i - 1].unwrap()].borrow().instruction.id;
                self.statements[block[i - 1].unwrap()]
                    .borrow_mut()
                    .instruction
                    .id = INVALID_ID;
                target_stmt = new_if;
            } else {
                self.statements[stmt_idx].borrow_mut().ty = StatementType::If;
                target_stmt = stmt_idx;
            }

            let prim = self.new_primitive(1);
            self.statements[target_stmt]
                .borrow_mut()
                .assignment
                .expressions
                .push(Some(prim));
            // C++ moves `[i + 1, index + 1)` into the IF's block.
            if i + 1 <= index && index < block.len() {
                let range: Vec<Option<usize>> =
                    block.splice(i + 1..=index, Vec::new()).collect();
                self.statements[target_stmt].borrow_mut().block = range;
            }
        }
    }

    /// Port of `clean_up`.
    fn clean_up(&mut self, function_idx: usize) {
        if self.functions[function_idx].borrow().has_debug_info {
            let param_names = self.functions[function_idx].borrow().parameter_names.clone();
            let mut f = self.functions[function_idx].borrow_mut();
            for i in 0..param_names.len() {
                let active = f
                    .slot_scope_collector
                    .slot_infos[i]
                    .active_slot_scope
                    .as_ref()
                    .map(|s| s.scope);
                if let Some(scope_idx) = active {
                    f.slot_scope_collector
                        .scopes[scope_idx]
                        .borrow_mut()
                        .name = param_names[i].clone();
                }
            }
        } else {
            let params =
                self.functions[function_idx].borrow().prototype.header.parameters as usize;
            let level_or_id = if self.minimize_diffs {
                self.functions[function_idx].borrow().level
            } else {
                self.functions[function_idx].borrow().id
            };
            let mut f = self.functions[function_idx].borrow_mut();
            f.parameter_names.resize(params, String::new());
            for i in 0..f.parameter_names.len() {
                f.parameter_names[i] = format!("arg_{}_{}", level_or_id, i);
                let active = f
                    .slot_scope_collector
                    .slot_infos[i]
                    .active_slot_scope
                    .as_ref()
                    .map(|s| s.scope);
                if let Some(scope_idx) = active {
                    f.slot_scope_collector
                        .scopes[scope_idx]
                        .borrow_mut()
                        .name = f.parameter_names[i].clone();
                }
            }
        }
        let mut variable_counter = 0u32;
        let mut iterator_counter = 0u32;
        let mut block = self.functions[function_idx].borrow().block.clone();
        let fn_clone = Rc::clone(&self.functions[function_idx]);
        self.clean_up_block(
            &fn_clone,
            &mut block,
            &mut variable_counter,
            &mut iterator_counter,
            None,
        );
        self.functions[function_idx].borrow_mut().block = block;
        let level_or_id = if self.minimize_diffs {
            self.functions[function_idx].borrow().level
        } else {
            self.functions[function_idx].borrow().id
        };
        let labels = self.functions[function_idx].borrow().labels.clone();
        let mut label_counter = 0u32;
        for i in 0..labels.len() {
            if labels[i].jump_ids.is_empty() {
                continue;
            }
            self.functions[function_idx].borrow_mut().labels[i]
                .name = format!("label_{}_{}", level_or_id, label_counter);
            label_counter += 1;
        }
    }



    /// The inner switch of the forward-declaration traversal
    /// (ast.cpp:3190-3208), shared by the ELSE case and the IF case's
    /// fall-through. `is_else_stmt` selects the target offset (2 vs 1).
    fn forward_decl_inner_switch(
        &self,
        function: &Rc<RefCell<Function>>,
        ci: &BlockInfo,
        scope_end: u32,
        is_else_stmt: bool,
    ) -> HoistStep {
        let next_idx = ci.block[ci.index + 1].unwrap();
        let next = &self.statements[next_idx];
        let next_ty = next.borrow().ty;
        let sub = if is_else_stmt { 2usize } else { 1usize };
        if matches!(
            next_ty,
            StatementType::Empty | StatementType::Goto | StatementType::Break
        ) {
            let (instr_ty, next_id) = {
                let t = next.borrow();
                (t.instruction.ty, t.instruction.id)
            };
            if instr_ty == BC_OP::Jmp {
                if scope_end < next_id {
                    return HoistStep::Stop;
                }
                if ci.index >= sub {
                    return HoistStep::Ascend(ci.block[ci.index - sub].unwrap());
                }
                return HoistStep::Stop; // C++ would read block[-N]
            }
            // falls through to the default case
        }
        // ---- default case (ast.cpp:3201-3205) ----
        // C++ reads `labels[block[index + 1]->instruction.label]` even for an
        // INVALID_ID label (out of bounds); bail out of the traversal instead.
        let next_label = next.borrow().instruction.label;
        let label_target = function
            .borrow()
            .labels
            .get(next_label as usize)
            .map(|l| l.target);
        match label_target {
            Some(t) if scope_end < t => HoistStep::Stop,
            Some(_) => {
                if ci.index >= sub {
                    HoistStep::Ascend(ci.block[ci.index - sub].unwrap())
                } else {
                    HoistStep::Stop
                }
            }
            None => HoistStep::Stop,
        }
    }

    /// Port of `clean_up_block` (ast.cpp:2958-3361).
    ///
    /// Returns the index of a statement that must replace the caller's
    /// statement at the recursion point: the WHILE conversion of
    /// ast.cpp:3064-3114 writes `previousBlock->block[previousBlock->index]`
    /// directly, but the parent block is only mutably reachable from the
    /// caller frame, so the replacement is deferred (at most one per call —
    /// the branch requires the block to hold exactly one statement).
    ///
    /// The forward-declaration hoist of ast.cpp:3214 writes into a `nullptr`
    /// slot of a parent block. Instead of a transient null, the IF case of
    /// `clean_up_block` pre-creates an empty forward-declaration placeholder
    /// there; descendants fill it in place (arena writes only) and the IF
    /// case erases it again if it stayed empty (C++ erases its nullptr at
    /// ast.cpp:3286).
    fn clean_up_block(
        &mut self,
        function: &Rc<RefCell<Function>>,
        block: &mut Vec<Option<usize>>,
        variable_counter: &mut u32,
        iterator_counter: &mut u32,
        previous_block: Option<&BlockInfo>,
    ) -> Option<usize> {
        let level_or_id = if self.minimize_diffs {
            function.borrow().level
        } else {
            function.borrow().id
        };

        // ast.cpp:3074/3110 replacement, deferred to the caller.
        let mut parent_replacement: Option<usize> = None;

        // C++ `std::vector<Variable*> declarations` — pointers into the
        // statement's variable list; cloned here (read-only afterwards).
        let mut declarations: Vec<Variable> = Vec::new();

        // ---- main loop (ast.cpp:2964-3290) ----
        let mut i = 0;
        while i < block.len() {
            let stmt_idx = block[i].unwrap();
            let stmt = Rc::clone(&self.statements[stmt_idx]);
            let stmt_ty = stmt.borrow().ty;

            // ---- NUMERIC_FOR / GENERIC_FOR (ast.cpp:2966-2992) ----
            if matches!(
                stmt_ty,
                StatementType::NumericFor | StatementType::GenericFor
            ) {
                if stmt_ty == StatementType::NumericFor {
                    // pop the trailing constant `1` (the default step);
                    // C++ has no size guard here.
                    let exprs = stmt.borrow().assignment.expressions.clone();
                    let last_is_one = exprs
                        .last()
                        .copied()
                        .flatten()
                        .map(|e| {
                            matches!(
                                &self.expressions[e].borrow().data,
                                ExpressionData::Constant(c)
                                    if c.ty == ConstantKind::Number && c.number == 1.0
                            )
                        })
                        .unwrap_or(false);
                    if last_is_one {
                        stmt.borrow_mut().assignment.expressions.pop();
                    }
                }
                if stmt_ty == StatementType::GenericFor {
                    loop {
                        let exprs = stmt.borrow().assignment.expressions.clone();
                        if exprs.len() <= 1 {
                            break;
                        }
                        let last_is_nil = exprs
                            .last()
                            .copied()
                            .flatten()
                            .map(|e| {
                                matches!(
                                    &self.expressions[e].borrow().data,
                                    ExpressionData::Constant(c) if c.ty == ConstantKind::Nil
                                )
                            })
                            .unwrap_or(false);
                        if last_is_nil {
                            stmt.borrow_mut().assignment.expressions.pop();
                        } else {
                            break;
                        }
                    }
                }
                // naming (ast.cpp:2980-2989)
                if function.borrow().has_debug_info {
                    let locals = stmt
                        .borrow()
                        .locals
                        .map(|l| function.borrow().locals[l].clone())
                        .unwrap_or_default();
                    let vars = stmt.borrow().assignment.variables.clone();
                    for j in 0..vars.len() {
                        if let Some(scope) = vars[j].slot_scope {
                            let resolved =
                                function.borrow().slot_scope_collector.resolve(&scope);
                            function
                                .borrow_mut()
                                .slot_scope_collector
                                .scopes[resolved.scope]
                                .borrow_mut()
                                .name = locals.names.get(j).cloned().unwrap_or_default();
                        }
                    }
                } else {
                    let vars = stmt.borrow().assignment.variables.clone();
                    for j in 0..vars.len() {
                        if let Some(scope) = vars[j].slot_scope {
                            let resolved =
                                function.borrow().slot_scope_collector.resolve(&scope);
                            function
                                .borrow_mut()
                                .slot_scope_collector
                                .scopes[resolved.scope]
                                .borrow_mut()
                                .name =
                                    format!("iter_{}_{}", level_or_id, *iterator_counter);
                            *iterator_counter += 1;
                        }
                    }
                }
                // recursion (ast.cpp:2991)
                let mut inner = stmt.borrow().block.clone();
                {
                    let fn_clone = Rc::clone(function);
                    self.clean_up_block(
                        &fn_clone,
                        &mut inner,
                        variable_counter,
                        iterator_counter,
                        None,
                    );
                }
                stmt.borrow_mut().block = inner;
                i += 1;
                continue;
            }

            // ---- LOOP (ast.cpp:2993-3124) ----
            if stmt_ty == StatementType::Loop {
                let loop_id = stmt.borrow().instruction.id;
                // Take the loop's block out so it can be restructured before
                // the recursion writes it back.
                let mut level0 =
                    std::mem::take(&mut self.statements[stmt_idx].borrow_mut().block);

                // ---- first walk: repeat conversion (ast.cpp:2994-3023) ----
                {
                    // None = level0 (the taken vector); Some(idx) = that
                    // statement's block in the arena.
                    let mut level_stmt: Option<usize> = None;
                    loop {
                        let cur_len = match level_stmt {
                            None => level0.len(),
                            Some(idx) => self.statements[idx].borrow().block.len(),
                        };
                        if cur_len == 0 {
                            break;
                        }
                        let back_idx = match level_stmt {
                            None => level0.last().copied().flatten().unwrap(),
                            Some(idx) => self.statements[idx].borrow().block.last().copied().flatten().unwrap(),
                        };
                        let back = Rc::clone(&self.statements[back_idx]);
                        let back_ty = back.borrow().ty;
                        if back_ty == StatementType::Declaration {
                            level_stmt = Some(back_idx);
                            continue;
                        }
                        let back_target = back.borrow().instruction.target;
                        let back_label = back.borrow().instruction.label;
                        if back_ty != StatementType::Goto
                            || back_target != loop_id
                            || function.borrow().is_valid_label(back_label)
                            || cur_len < 2
                        {
                            break;
                        }
                        let second_idx = match level_stmt {
                            None => level0[cur_len - 2].unwrap(),
                            Some(idx) => {
                                self.statements[idx].borrow().block[cur_len - 2].unwrap()
                            }
                        };
                        let second = Rc::clone(&self.statements[second_idx]);
                        let second_ty = second.borrow().ty;
                        let mut erased = false;
                        if second_ty == StatementType::Break {
                            let (bid, bt) = {
                                let t = back.borrow();
                                (t.instruction.id, t.instruction.target)
                            };
                            let (sid, st) = {
                                let t = second.borrow();
                                (t.instruction.id, t.instruction.target)
                            };
                            function.borrow_mut().remove_jump(bid, bt);
                            function.borrow_mut().remove_jump(sid, st);
                            stmt.borrow_mut().ty = StatementType::Repeat;
                            let prim = self.new_primitive(2);
                            stmt.borrow_mut()
                                .assignment
                                .expressions
                                .push(Some(prim));
                            second.borrow_mut().ty = StatementType::Empty;
                            erased = true;
                        } else if second_ty == StatementType::If {
                            let sb = second.borrow().block.clone();
                            if sb.len() == 1 {
                                let sb_back_idx = sb[0].unwrap();
                                let sb_back_ty =
                                    self.statements[sb_back_idx].borrow().ty;
                                if sb_back_ty == StatementType::Break {
                                    let (bid, bt) = {
                                        let t = back.borrow();
                                        (t.instruction.id, t.instruction.target)
                                    };
                                    let (sbid, sbt) = {
                                        let t = self.statements[sb_back_idx].borrow();
                                        (t.instruction.id, t.instruction.target)
                                    };
                                    function.borrow_mut().remove_jump(bid, bt);
                                    function.borrow_mut().remove_jump(sbid, sbt);
                                    stmt.borrow_mut().ty = StatementType::Repeat;
                                    // C++ pushes the IF's condition expression
                                    // pointer directly (shared expression).
                                    let cond = second.borrow().assignment.expressions.last().copied().flatten();
                                    if let Some(c) = cond {
                                        stmt.borrow_mut()
                                            .assignment
                                            .expressions
                                            .push(Some(c));
                                    }
                                    second.borrow_mut().ty = StatementType::Empty;
                                    erased = true;
                                }
                            }
                        }
                        if erased {
                            match level_stmt {
                                None => {
                                    level0.pop();
                                }
                                Some(idx) => {
                                    self.statements[idx].borrow_mut().block.pop();
                                }
                            }
                        }
                        break; // ast.cpp:3022 — the walk always ends here
                    }
                }

                // ---- while/repeat conversion (ast.cpp:3025-3121) ----
                if stmt.borrow().ty == StatementType::Loop && !level0.is_empty() {
                    let back_idx = level0.last().copied().flatten().unwrap();
                    let back = Rc::clone(&self.statements[back_idx]);
                    if back.borrow().ty == StatementType::Goto {
                        let back_target = back.borrow().instruction.target;
                        if stmt.borrow().instruction.id == back_target {
                            // simple `while` (ast.cpp:3026-3031)
                            let (bid, bt) = {
                                let t = back.borrow();
                                (t.instruction.id, t.instruction.target)
                            };
                            function.borrow_mut().remove_jump(bid, bt);
                            stmt.borrow_mut().ty = StatementType::While;
                            let prim = self.new_primitive(2);
                            stmt.borrow_mut()
                                .assignment
                                .expressions
                                .push(Some(prim));
                            back.borrow_mut().ty = StatementType::Empty;
                        } else if block.len() != 1 {
                            // elseif-chain scan (ast.cpp:3032-3063)
                            let mut j = i;
                            loop {
                                if j == 0 {
                                    break;
                                }
                                j -= 1;
                                let j_idx = block[j].unwrap();
                                let j_ty = self.statements[j_idx].borrow().ty;
                                let j_empty =
                                    self.statements[j_idx].borrow().block.is_empty();
                                if j_ty != StatementType::If || !j_empty {
                                    break;
                                }
                                let j_label =
                                    self.statements[j_idx].borrow().instruction.label;
                                if !function.borrow().is_valid_label(j_label) {
                                    continue;
                                }
                                let i_idx = block[i].unwrap();
                                let i_label =
                                    self.statements[i_idx].borrow().instruction.label;
                                let loop_back_idx =
                                    level0.last().copied().flatten().unwrap();
                                let loop_back_target =
                                    self.statements[loop_back_idx].borrow().instruction.target;
                                if function.borrow().is_valid_label(i_label)
                                    || function
                                        .borrow()
                                        .labels[j_label as usize]
                                        .target
                                        != loop_back_target
                                {
                                    break;
                                }
                                let (gbid, gbt) = {
                                    let t = self.statements[loop_back_idx].borrow();
                                    (t.instruction.id, t.instruction.target)
                                };
                                function.borrow_mut().remove_jump(gbid, gbt);
                                self.statements[i_idx].borrow_mut().ty =
                                    StatementType::While;
                                self.statements[i_idx].borrow_mut().instruction.label =
                                    j_label;

                                // inner for (ast.cpp:3042-3059)
                                while i != j {
                                    let prev_idx = block[i - 1].unwrap();
                                    let prev_cond = self.statements[prev_idx].borrow()
                                        .assignment
                                        .expressions
                                        .last()
                                        .copied()
                                        .flatten();
                                    let prim = self.new_primitive(2);
                                    let or_expr =
                                        self.new_expression(ExpressionType::BinaryOperation);
                                    self.expressions[or_expr].borrow_mut().data =
                                        ExpressionData::BinaryOperation(Box::new(
                                            BinaryOperation {
                                                ty: BinaryOp::Or,
                                                left_operand: prev_cond,
                                                right_operand: Some(prim),
                                            },
                                        ));
                                    let cur_idx = block[i].unwrap();
                                    let has_exprs = !self.statements[cur_idx].borrow()
                                        .assignment
                                        .expressions
                                        .is_empty();
                                    if has_exprs {
                                        let cur_back = self.statements[cur_idx].borrow()
                                            .assignment
                                            .expressions
                                            .last()
                                            .copied()
                                            .flatten();
                                        let and_expr =
                                            self.new_expression(ExpressionType::BinaryOperation);
                                        self.expressions[and_expr].borrow_mut().data =
                                            ExpressionData::BinaryOperation(Box::new(
                                                BinaryOperation {
                                                    ty: BinaryOp::And,
                                                    left_operand: Some(or_expr),
                                                    right_operand: cur_back,
                                                },
                                            ));
                                        if let Some(pe) = self.statements[prev_idx].borrow_mut()
                                            .assignment
                                            .expressions
                                            .last_mut()
                                        {
                                            *pe = Some(and_expr);
                                        }
                                        if let Some(ce) = self.statements[cur_idx].borrow_mut()
                                            .assignment
                                            .expressions
                                            .last_mut()
                                        {
                                            *ce = Some(and_expr);
                                        }
                                    } else {
                                        self.statements[cur_idx].borrow_mut().assignment
                                            .expressions = vec![Some(or_expr)];
                                    }
                                    block.remove(i - 1);
                                    i -= 1;
                                }

                                // ast.cpp:3061
                                if let Some(bx) = level0.last().copied().flatten() {
                                    self.statements[bx].borrow_mut().ty =
                                        StatementType::Empty;
                                }
                                break; // leaves the j scan
                            }
                        } else if let Some(pb) = previous_block {
                            // previousBlock case (ast.cpp:3064-3114)
                            let pb_idx_stmt = pb.block[pb.index].unwrap();
                            let pb_stmt_ty = self.statements[pb_idx_stmt].borrow().ty;
                            let loop_label = stmt.borrow().instruction.label;
                            if pb_stmt_ty == StatementType::If
                                && !function.borrow().is_valid_label(loop_label)
                            {
                                let pb_if_label =
                                    self.statements[pb_idx_stmt].borrow().instruction.label;
                                let loop_back_idx = level0.last().copied().flatten().unwrap();
                                let loop_back_target =
                                    self.statements[loop_back_idx].borrow().instruction.target;
                                if function.borrow().is_valid_label(pb_if_label) {
                                    if function
                                        .borrow()
                                        .labels[pb_if_label as usize]
                                        .target
                                        == loop_back_target
                                    {
                                        // ast.cpp:3067-3075
                                        let (bid, bt) = {
                                            let t = self.statements[loop_back_idx].borrow();
                                            (t.instruction.id, t.instruction.target)
                                        };
                                        function.borrow_mut().remove_jump(bid, bt);
                                        stmt.borrow_mut().ty = StatementType::While;
                                        let cond = self.statements[pb_idx_stmt].borrow()
                                            .assignment
                                            .expressions
                                            .last()
                                            .copied()
                                            .flatten();
                                        if let Some(c) = cond {
                                            stmt.borrow_mut()
                                                .assignment
                                                .expressions
                                                .push(Some(c));
                                        }
                                        stmt.borrow_mut().instruction.label = pb_if_label;
                                        self.statements[loop_back_idx].borrow_mut().ty =
                                            StatementType::Empty;
                                        // previousBlock->block[index] = block[i]
                                        parent_replacement = Some(stmt_idx);
                                    }
                                } else {
                                    // ast.cpp:3076-3113
                                    let pi = pb.index;
                                    if pi > 0 {
                                        let mut j = pi - 1;
                                        loop {
                                            if j == 0 {
                                                break;
                                            }
                                            j -= 1;
                                            let pj = pb.block[j].unwrap();
                                            let pj_ty =
                                                self.statements[pj].borrow().ty;
                                            let pj_empty =
                                                self.statements[pj].borrow().block.is_empty();
                                            if pj_ty != StatementType::If || !pj_empty {
                                                break;
                                            }
                                            let pj_label =
                                                self.statements[pj].borrow().instruction.label;
                                            if !function.borrow().is_valid_label(pj_label) {
                                                continue;
                                            }
                                            if function
                                                .borrow()
                                                .labels[pj_label as usize]
                                                .target
                                                != loop_back_target
                                            {
                                                break;
                                            }
                                            let (bid, bt) = {
                                                let t = self.statements[loop_back_idx].borrow();
                                                (t.instruction.id, t.instruction.target)
                                            };
                                            function.borrow_mut().remove_jump(bid, bt);
                                            stmt.borrow_mut().ty =
                                                StatementType::While;
                                            let pb_if_cond = self.statements[pb_idx_stmt]
                                                .borrow()
                                                .assignment
                                                .expressions
                                                .last()
                                                .copied()
                                                .flatten();
                                            let and_expr =
                                                self.new_expression(ExpressionType::BinaryOperation);
                                            self.expressions[and_expr].borrow_mut().data =
                                                ExpressionData::BinaryOperation(Box::new(
                                                    BinaryOperation {
                                                        ty: BinaryOp::And,
                                                        left_operand: None,
                                                        right_operand: pb_if_cond,
                                                    },
                                                ));
                                            stmt.borrow_mut().assignment.expressions =
                                                vec![Some(and_expr)];
                                            stmt.borrow_mut().instruction.label = pj_label;
                                            self.statements[pj].borrow_mut().instruction.label =
                                                INVALID_ID;

                                            // inner for (ast.cpp:3090-3107):
                                            // j != previousBlock->index - 1; j++
                                            let limit = pi - 1;
                                            while j != limit {
                                                let pj2 = pb.block[j].unwrap();
                                                let pj2_cond = self.statements[pj2].borrow()
                                                    .assignment
                                                    .expressions
                                                    .last()
                                                    .copied()
                                                    .flatten();
                                                let prim = self.new_primitive(2);
                                                let or_expr =
                                                    self.new_expression(ExpressionType::BinaryOperation);
                                                self.expressions[or_expr].borrow_mut().data =
                                                    ExpressionData::BinaryOperation(Box::new(
                                                        BinaryOperation {
                                                            ty: BinaryOp::Or,
                                                            left_operand: pj2_cond,
                                                            right_operand: Some(prim),
                                                        },
                                                    ));
                                                let chain_left = {
                                                    let ce = self.statements[stmt_idx].borrow()
                                                        .assignment
                                                        .expressions
                                                        .last()
                                                        .copied()
                                                        .flatten();
                                                    ce.and_then(|e| {
                                                        match &self.expressions[e].borrow().data {
                                                            ExpressionData::BinaryOperation(bop) => bop.left_operand,
                                                            _ => None,
                                                        }
                                                    })
                                                };
                                                if chain_left.is_some() {
                                                    let new_and =
                                                        self.new_expression(ExpressionType::BinaryOperation);
                                                    self.expressions[new_and].borrow_mut().data =
                                                        ExpressionData::BinaryOperation(Box::new(
                                                            BinaryOperation {
                                                                ty: BinaryOp::And,
                                                                left_operand: chain_left,
                                                                right_operand: Some(or_expr),
                                                            },
                                                        ));
                                                    // previousBlock->block[j]->exprs.back() = new_and
                                                    if let Some(pe) = self.statements[pj2].borrow_mut()
                                                        .assignment
                                                        .expressions
                                                        .last_mut()
                                                    {
                                                        *pe = Some(new_and);
                                                    }
                                                    // block[i]->AND.leftOperand = new_and
                                                    let and_idx = self.statements[stmt_idx].borrow()
                                                        .assignment
                                                        .expressions
                                                        .last()
                                                        .copied()
                                                        .flatten();
                                                    if let Some(ai) = and_idx {
                                                        if let ExpressionData::BinaryOperation(bop) =
                                                            &mut self.expressions[ai].borrow_mut().data
                                                        {
                                                            bop.left_operand = Some(new_and);
                                                        }
                                                    }
                                                } else {
                                                    // block[i]->AND.leftOperand = or_expr
                                                    let and_idx = self.statements[stmt_idx].borrow()
                                                        .assignment
                                                        .expressions
                                                        .last()
                                                        .copied()
                                                        .flatten();
                                                    if let Some(ai) = and_idx {
                                                        if let ExpressionData::BinaryOperation(bop) =
                                                            &mut self.expressions[ai].borrow_mut().data
                                                        {
                                                            bop.left_operand = Some(or_expr);
                                                        }
                                                    }
                                                }
                                                self.statements[pj2].borrow_mut().ty =
                                                    StatementType::Empty;
                                                j += 1;
                                            }

                                            // ast.cpp:3109-3110
                                            self.statements[loop_back_idx].borrow_mut().ty =
                                                StatementType::Empty;
                                            parent_replacement = Some(stmt_idx);
                                            break; // leaves the j scan
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // ast.cpp:3117-3120
                if stmt.borrow().ty == StatementType::Loop {
                    stmt.borrow_mut().ty = StatementType::Repeat;
                    let prim = self.new_primitive(2);
                    stmt.borrow_mut()
                        .assignment
                        .expressions
                        .push(Some(prim));
                }

                // recursion (ast.cpp:3123) + write-back
                {
                    let fn_clone = Rc::clone(function);
                    self.clean_up_block(
                        &fn_clone,
                        &mut level0,
                        variable_counter,
                        iterator_counter,
                        None,
                    );
                }
                self.statements[stmt_idx].borrow_mut().block = level0;
                i += 1;
                continue;
            }

            // ---- BREAK (ast.cpp:3125-3127) ----
            if stmt_ty == StatementType::Break {
                let (bid, bt) = {
                    let t = stmt.borrow();
                    (t.instruction.id, t.instruction.target)
                };
                function.borrow_mut().remove_jump(bid, bt);
                i += 1;
                continue;
            }

            // ---- DECLARATION (ast.cpp:3128-3140) ----
            if stmt_ty == StatementType::Declaration {
                // pop trailing NIL expressions (no size guard in C++)
                loop {
                    let exprs = stmt.borrow().assignment.expressions.clone();
                    if exprs.is_empty() {
                        break;
                    }
                    let is_nil = exprs
                        .last()
                        .copied()
                        .flatten()
                        .map(|e| {
                            matches!(
                                &self.expressions[e].borrow().data,
                                ExpressionData::Constant(c) if c.ty == ConstantKind::Nil
                            )
                        })
                        .unwrap_or(false);
                    if is_nil {
                        stmt.borrow_mut().assignment.expressions.pop();
                    } else {
                        break;
                    }
                }
                // name the variables from the local debug info
                let locals = stmt
                    .borrow()
                    .locals
                    .map(|l| function.borrow().locals[l].clone())
                    .unwrap_or_default();
                let vars = stmt.borrow().assignment.variables.clone();
                for j in 0..vars.len() {
                    if let Some(scope) = vars[j].slot_scope {
                        let resolved =
                            function.borrow().slot_scope_collector.resolve(&scope);
                        function
                            .borrow_mut()
                            .slot_scope_collector
                            .scopes[resolved.scope]
                            .borrow_mut()
                            .name = locals.names.get(j).cloned().unwrap_or_default();
                    }
                }
                // recursion (ast.cpp:3139)
                let mut inner = stmt.borrow().block.clone();
                {
                    let fn_clone = Rc::clone(function);
                    self.clean_up_block(
                        &fn_clone,
                        &mut inner,
                        variable_counter,
                        iterator_counter,
                        None,
                    );
                }
                stmt.borrow_mut().block = inner;
                i += 1;
                continue;
            }

            // ---- ASSIGNMENT (ast.cpp:3141-3252) ----
            if stmt_ty == StatementType::Assignment {
                // ---- table folding (ast.cpp:3142-3158) ----
                let fold = {
                    let vars = stmt.borrow().assignment.variables.clone();
                    let exprs = stmt.borrow().assignment.expressions.clone();
                    let ok = vars.len() == 1
                        && vars[0].ty == VariableType::Slot
                        && exprs.len() == 1;
                    if ok {
                        let no_usages = vars[0].slot_scope.map(|s| {
                            let r = function.borrow().slot_scope_collector.resolve(&s);
                            function.borrow().slot_scope_collector.scopes[r.scope].borrow().usages == 0
                        });
                        let te = exprs[0];
                        let table_ok = te
                            .map(|e| {
                                matches!(
                                    &self.expressions[e].borrow().data,
                                    ExpressionData::Table(t)
                                        if t.fields.len() == 1
                                            && t.constants_list.is_empty()
                                            && t.constants_fields.is_empty()
                                            && t.multres_field.is_none()
                                )
                            })
                            .unwrap_or(false);
                        // C++ dereferences a null slotScope here; bail out instead.
                        no_usages.unwrap_or(false) && table_ok
                    } else {
                        false
                    }
                };
                if fold {
                    let te = stmt.borrow().assignment.expressions[0].unwrap();
                    let (key, value) = {
                        let b = self.expressions[te].borrow();
                        if let ExpressionData::Table(t) = &b.data {
                            (t.fields[0].key, t.fields[0].value)
                        } else {
                            (None, None)
                        }
                    };
                    let (slot, scope) = {
                        let v = &stmt.borrow().assignment.variables[0];
                        (v.slot, v.slot_scope.unwrap_or_default())
                    };
                    function
                        .borrow_mut()
                        .slot_scope_collector
                        .remove_scope(slot, scope);
                    {
                        let mut v = &mut stmt.borrow_mut().assignment.variables[0];
                        v.ty = VariableType::TableIndex;
                        v.table = Some(te);
                        v.table_index = key;
                    }
                    stmt.borrow_mut().assignment.expressions[0] = value;
                    if let ExpressionData::Table(t) =
                        &mut self.expressions[te].borrow_mut().data
                    {
                        t.fields.pop();
                    }
                    i += 1;
                    continue;
                }

                // ---- naming / collection (ast.cpp:3160-3169) ----
                let mut forward_declaration = false;
                {
                    let vars = stmt.borrow().assignment.variables.clone();
                    for j in 0..vars.len() {
                        let is_slot = vars[j].ty == VariableType::Slot;
                        let scope = vars[j].slot_scope;
                        let has_name = match scope {
                            Some(s) => {
                                let r = function
                                    .borrow()
                                    .slot_scope_collector
                                    .resolve(&s);
                                !function.borrow().slot_scope_collector.scopes[r.scope]
                                    .borrow()
                                    .name
                                    .is_empty()
                            }
                            // C++ dereferences a null slotScope here; treat
                            // the variable as named so nothing is collected.
                            None => true,
                        };
                        if !is_slot || has_name || scope.is_none() {
                            forward_declaration = true;
                            continue;
                        }
                        declarations.push(vars[j].clone());
                        let r = function.borrow().slot_scope_collector.resolve(&scope.unwrap());
                        function
                            .borrow_mut()
                            .slot_scope_collector
                            .scopes[r.scope]
                            .borrow_mut()
                            .name = format!("var_{}_{}", level_or_id, *variable_counter);
                        *variable_counter += 1;
                    }
                }

                // ---- declaration conversion (ast.cpp:3171-3242) ----
                if !declarations.is_empty() {
                    block.insert(i, None); // C++'s nullptr
                    i += 1;

                    for decl in declarations.clone() {
                        let decl_scope_end = decl.slot_scope.map(|s| {
                            let r = function.borrow().slot_scope_collector.resolve(&s);
                            function.borrow().slot_scope_collector.scopes[r.scope].borrow().scope_end
                        });
                        // C++ dereferences a null slotScope here; skip the
                        // traversal for such variables.
                        let decl_scope_begin = decl.slot_scope.map(|s| {
                            let r = function.borrow().slot_scope_collector.resolve(&s);
                            function.borrow().slot_scope_collector.scopes[r.scope].borrow().scope_begin
                        });

                        // ---- traversal (ast.cpp:3176-3212) ----
                        // Default target: the inserted nullptr at block[i-1].
                        let mut target_stmt: Option<usize> = None;
                        if let Some(_unused) = decl_scope_end {
                            let mut cur: Option<&BlockInfo> = previous_block;
                            while let Some(c) = cur {
                                let next_cur = c.previous;
                                if c.index == c.block.len() - 1 {
                                    cur = next_cur;
                                    continue;
                                }
                                let ci_stmt_idx = c.block[c.index].unwrap();
                                let ci_stmt_ty =
                                    self.statements[ci_stmt_idx].borrow().ty;
                                let mut ascended = false;
                                let mut stop = false;
                                match ci_stmt_ty {
                                    StatementType::If => {
                                        let next_ty = if c.index + 1 < c.block.len() {
                                            self.statements[c.block[c.index + 1].unwrap()]
                                                .borrow()
                                                .ty
                                        } else {
                                            StatementType::Empty
                                        };
                                        if next_ty == StatementType::Else {
                                            let then_back_id = {
                                                let tb = self.statements[ci_stmt_idx].borrow().block.clone();
                                                tb.last().copied().flatten().map(|x| {
                                                    self.statements[x].borrow().instruction.id
                                                })
                                            };
                                            if let Some(tbid) = then_back_id {
                                                if decl_scope_end.unwrap() <= tbid {
                                                    stop = true;
                                                } else {
                                                    if c.index >= 1 {
                                                        target_stmt =
                                                            Some(c.block[c.index - 1].unwrap());
                                                        forward_declaration = true;
                                                        ascended = true;
                                                    } else {
                                                        stop = true;
                                                    }
                                                }
                                            }
                                        } else if !stop {
                                            // C++ falls through to the ELSE case.
                                            match self.forward_decl_inner_switch(
                                                function, c, decl_scope_end.unwrap(), false,
                                            ) {
                                                HoistStep::Stop => stop = true,
                                                HoistStep::Ascend(t) => {
                                                    target_stmt = Some(t);
                                                    forward_declaration = true;
                                                    ascended = true;
                                                }
                                            }
                                        }
                                    }
                                    StatementType::Else => {
                                        match self.forward_decl_inner_switch(
                                            function, c, decl_scope_end.unwrap(), true,
                                        ) {
                                            HoistStep::Stop => stop = true,
                                            HoistStep::Ascend(t) => {
                                                target_stmt = Some(t);
                                                forward_declaration = true;
                                                ascended = true;
                                            }
                                        }
                                    }
                                    _ => {
                                        // outer switch does nothing -> break
                                        stop = true;
                                    }
                                }
                                if stop {
                                    break;
                                }
                                if ascended {
                                    cur = next_cur;
                                    continue;
                                }
                                break; // ast.cpp:3211
                            }
                        }

                        // ---- target resolution + variable append (ast.cpp:3214-3220) ----
                        let target = match target_stmt {
                            Some(t) => t,
                            None => match block[i - 1] {
                                Some(s) => s,
                                None => {
                                    let nd = self.new_statement(StatementType::Declaration);
                                    {
                                        let mut s = self.statements[nd].borrow_mut();
                                        s.assignment.forward_declaration = true;
                                    }
                                    block[i - 1] = Some(nd);
                                    nd
                                }
                            },
                        };
                        // First fill mirrors ast.cpp:3214-3217 (the C++ creates
                        // the target then and sets forwardDeclaration/target);
                        // in this port parent placeholders are pre-created.
                        {
                            let is_empty = self.statements[target]
                                .borrow()
                                .assignment
                                .variables
                                .is_empty();
                            if is_empty {
                                let mut s = self.statements[target].borrow_mut();
                                s.assignment.forward_declaration = true;
                                if let Some(sb) = decl_scope_begin {
                                    s.instruction.target = sb;
                                }
                            }
                        }
                        let mut t = self.statements[target].borrow_mut();
                        t.assignment.variables.push(decl.clone());
                        drop(t);
                    }

                    // ---- ast.cpp:3223-3234 ----
                    if !forward_declaration {
                        {
                            let mut s = self.statements[stmt_idx].borrow_mut();
                            s.ty = StatementType::Declaration;
                            s.assignment.forward_declaration = true;
                            let prev_target = block[i - 1]
                                .map(|p| self.statements[p].borrow().instruction.target)
                                .unwrap_or(INVALID_ID);
                            s.instruction.target = prev_target;
                        }
                        block[i - 1] = None; // C++ `block[i - 1] = nullptr`
                        // pop trailing NIL expressions
                        loop {
                            let exprs = stmt.borrow().assignment.expressions.clone();
                            if exprs.is_empty() {
                                break;
                            }
                            let is_nil = exprs
                                .last()
                                .copied()
                                .flatten()
                                .map(|e| {
                                    matches!(
                                        &self.expressions[e].borrow().data,
                                        ExpressionData::Constant(c) if c.ty == ConstantKind::Nil
                                    )
                                })
                                .unwrap_or(false);
                            if is_nil {
                                stmt.borrow_mut().assignment.expressions.pop();
                            } else {
                                break;
                            }
                        }
                    }

                    // ---- ast.cpp:3236-3239 ----
                    if block[i - 1].is_none() {
                        i -= 1;
                        block.remove(i);
                    }

                    declarations.clear();
                }

                // ---- ast.cpp:3244-3250 ----
                if self.statements[stmt_idx].borrow().ty == StatementType::Assignment {
                    loop {
                        let exprs = stmt.borrow().assignment.expressions.clone();
                        if exprs.len() <= 1 {
                            break;
                        }
                        let is_nil = exprs
                            .last()
                            .copied()
                            .flatten()
                            .map(|e| {
                                matches!(
                                    &self.expressions[e].borrow().data,
                                    ExpressionData::Constant(c) if c.ty == ConstantKind::Nil
                                )
                            })
                            .unwrap_or(false);
                        if is_nil {
                            stmt.borrow_mut().assignment.expressions.pop();
                        } else {
                            break;
                        }
                    }
                }

                i += 1;
                continue;
            }

            // ---- IF (ast.cpp:3253-3288) ----
            if stmt_ty == StatementType::If {
                // C++ inserts a transient nullptr here; this port pre-creates
                // the forward-declaration placeholder in its stead (descendants
                // fill it in place; it is erased below if it stayed empty —
                // C++ erases its nullptr at ast.cpp:3286).
                let placeholder = self.new_statement(StatementType::Declaration);
                self.statements[placeholder].borrow_mut().assignment.forward_declaration =
                    true;
                block.insert(i, Some(placeholder));
                i += 1;
                let bi = i; // blockInfo.index

                let if_idx = block[bi].unwrap();
                let repl = {
                    let fn_clone = Rc::clone(function);
                    let info = BlockInfo::new(block.as_slice(), bi, previous_block);
                    let mut inner = self.statements[if_idx].borrow().block.clone();
                    let r = self.clean_up_block(
                        &fn_clone,
                        &mut inner,
                        variable_counter,
                        iterator_counter,
                        Some(&info),
                    );
                    self.statements[if_idx].borrow_mut().block = inner;
                    r
                };
                if let Some(r) = repl {
                    block[bi] = Some(r);
                }

                // false-condition check (ast.cpp:3258-3261)
                let cur_idx = block[bi].unwrap();
                let empty_then_false = {
                    let s = self.statements[cur_idx].borrow();
                    s.block.is_empty()
                        && s.assignment
                            .expressions
                            .last()
                            .copied()
                            .flatten()
                            .map(|e| {
                                matches!(
                                    &self.expressions[e].borrow().data,
                                    ExpressionData::Constant(c) if c.ty == ConstantKind::False
                                )
                            })
                            .unwrap_or(false)
                };
                if empty_then_false {
                    self.statements[cur_idx].borrow_mut().ty = StatementType::Empty;
                }

                // else handling (ast.cpp:3263-3279)
                if bi + 1 < block.len()
                    && self.statements[block[bi + 1].unwrap()].borrow().ty == StatementType::Else
                {
                    i += 1;
                    let else_idx = block[i].unwrap();
                    if self.statements[block[i - 1].unwrap()].borrow().ty == StatementType::Empty {
                        // merge the else contents into the parent (ast.cpp:3266-3270)
                        self.statements[else_idx].borrow_mut().ty = StatementType::Empty;
                        let else_block = self.statements[else_idx].borrow().block.clone();
                        block.splice(i + 1..i + 1, else_block);
                        self.statements[else_idx].borrow_mut().block = Vec::new();
                    } else {
                        let r = {
                            let fn_clone = Rc::clone(function);
                            let info =
                                BlockInfo::new(block.as_slice(), bi + 1, previous_block);
                            let mut inner = self.statements[else_idx].borrow().block.clone();
                            let rr = self.clean_up_block(
                                &fn_clone,
                                &mut inner,
                                variable_counter,
                                iterator_counter,
                                Some(&info),
                            );
                            self.statements[else_idx].borrow_mut().block = inner;
                            rr
                        };
                        if let Some(rr) = r {
                            block[i] = Some(rr);
                        }
                        if self.statements[else_idx].borrow().block.is_empty() {
                            self.statements[else_idx].borrow_mut().ty =
                                StatementType::Empty;
                        }
                    }
                }

                // placeholder resolution (ast.cpp:3281-3288)
                let ph_idx = block[bi - 1].unwrap();
                let filled = !self.statements[ph_idx]
                    .borrow()
                    .assignment
                    .variables
                    .is_empty();
                if filled {
                    // C++ ast.cpp:3282: target = statement at blockInfo.index
                    let cur = block[bi].unwrap();
                    let cur_id = self.statements[cur].borrow().instruction.id;
                    self.statements[ph_idx].borrow_mut().instruction.target = cur_id;
                } else {
                    block.remove(bi - 1);
                    i -= 1;
                }
                i += 1;
                continue;
            }

            i += 1;
        }

        // ---- second loop (ast.cpp:3292-3308) ----
        let mut i = 0;
        while i < block.len() {
            let stmt_idx = block[i].unwrap();
            if function
                .borrow()
                .is_valid_label(self.statements[stmt_idx].borrow().instruction.label)
            {
                let label_stmt = self.new_statement(StatementType::Label);
                block.insert(i, Some(label_stmt));
                let next_sidx = block[i + 1].unwrap();
                self.statements[label_stmt]
                    .borrow_mut()
                    .instruction
                    .label = self.statements[next_sidx].borrow().instruction.label;
                i += 1;
            }

            let sidx = block[i].unwrap();
            let stmt_ty = self.statements[sidx].borrow().ty;
            match stmt_ty {
                StatementType::Empty => {
                    block.remove(i);
                    i -= 1;
                }
                StatementType::Goto => {
                    let target = self.statements[sidx].borrow().instruction.target;
                    let label = function.borrow().get_label_from_id(target);
                    self.statements[sidx].borrow_mut().instruction.label = label;
                }
                _ => {}
            }

            i += 1;
        }

        // ---- third loop (ast.cpp:3310-3360) ----
        // C++ `std::vector<uint32_t> labels` holds block indices.
        let mut label_indices: Vec<usize> = Vec::new();
        let mut i3 = block.len();
        while i3 > 0 {
            i3 -= 1;
            let si = block[i3].unwrap();
            if self.statements[si].borrow().ty != StatementType::Declaration {
                continue;
            }

            if self.statements[si].borrow().assignment.forward_declaration {
                let target = self.statements[si].borrow().instruction.target;
                let mut j = i3;
                while j < block.len() {
                    let sj = block[j].unwrap();
                    if self.statements[sj].borrow().ty != StatementType::Label {
                        j += 1;
                        continue;
                    }
                    let label = self.statements[sj].borrow().instruction.label;
                    let front = function
                        .borrow()
                        .labels
                        .get(label as usize)
                        .and_then(|l| l.jump_ids.first().copied());
                    if let Some(f) = front {
                        if f < target {
                            // inner k loop (ast.cpp:3320-3322)
                            let kk = label_indices.len();
                            let mut idx = kk;
                            while idx > 0 {
                                idx -= 1;
                                let bk = label_indices[idx];
                                let lbk = self.statements[block[bk].unwrap()].borrow().instruction.label;
                                let back_k = function
                                    .borrow()
                                    .labels
                                    .get(lbk as usize)
                                    .and_then(|l| l.jump_ids.last().copied());
                                let lj = self.statements[sj].borrow().instruction.label;
                                let ltarget = function
                                    .borrow()
                                    .labels
                                    .get(lj as usize)
                                    .map(|l| l.target);
                                if let (Some(bkv), Some(ltv)) = (back_k, ltarget) {
                                    if bkv >= ltv {
                                        j = bk;
                                    }
                                }
                            }
                            // create the DO at i3 and move [i3+1 .. j+1) into it
                            let do_stmt = self.new_statement(StatementType::Do);
                            block.insert(i3, Some(do_stmt));
                            let j2 = j + 1;
                            if i3 + 1 < j2 {
                                let moved: Vec<Option<usize>> =
                                    block.splice(i3 + 1..j2, Vec::new()).collect();
                                self.statements[do_stmt].borrow_mut().block = moved;
                            }
                            // nested-DO merge (ast.cpp:3330-3336)
                            let last_moved = self.statements[do_stmt].borrow().block.last().copied().flatten();
                            if let Some(lm) = last_moved {
                                if self.statements[lm].borrow().ty == StatementType::Do {
                                    let nested = self.statements[lm].borrow().block.clone();
                                    let pos = self.statements[do_stmt].borrow().block.len() - 1;
                                    self.statements[do_stmt].borrow_mut().block.splice(pos..pos, nested);
                                    self.statements[lm].borrow_mut().block = Vec::new();
                                    self.statements[do_stmt].borrow_mut().block.pop();
                                }
                            }
                            break;
                        }
                    }
                    // ast.cpp:3341
                    if let Some(lb) = function.borrow().labels.get(label as usize) {
                        if let Some(b) = lb.jump_ids.last().copied() {
                            if b > lb.target {
                                label_indices.push(j);
                            }
                        }
                    }
                    j += 1;
                }
                label_indices.clear();
                continue;
            }

            if i3 == block.len() - 1 {
                // unwrap: move the declaration's block contents to the end
                // (ast.cpp:3348-3354)
                let contents =
                    std::mem::take(&mut self.statements[si].borrow_mut().block);
                block.extend(contents);
                continue;
            }

            // wrap in a DO with a copied declaration in front
            // (ast.cpp:3356-3359)
            let new_decl = self.new_statement(StatementType::Declaration);
            {
                let src = self.statements[si].borrow();
                let mut nd = self.statements[new_decl].borrow_mut();
                nd.assignment.variables = src.assignment.variables.clone();
                nd.assignment.expressions = src.assignment.expressions.clone();
            }
            {
                let mut db = self.statements[si].borrow_mut();
                db.block.insert(0, Some(new_decl));
                db.ty = StatementType::Do;
            }
        }

        parent_replacement
    }
}
