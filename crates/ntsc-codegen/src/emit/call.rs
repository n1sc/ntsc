//! Call emission: argument preparation, spread, stdlib calls.

use super::*;
use ntsc_ast::expr::FunctionParam;

/// Get a basic value result from a call site. A `void` return produces no
/// basic value; callers still get a placeholder so call expressions can be
/// used in statement position.
pub(crate) fn call_result_to_value<'ctx>(
    fn_ctx: &FunctionContext<'ctx, '_>,
    result: &inkwell::values::CallSiteValue<'ctx>,
) -> BasicValueEnum<'ctx> {
    result
        .try_as_basic_value()
        .basic()
        .unwrap_or_else(|| default_llvm_value(&Ty::Any, fn_ctx.context))
}

fn normalize_ffi_result<'ctx>(
    fn_ctx: &mut FunctionContext<'ctx, '_>,
    value: BasicValueEnum<'ctx>,
    ty: &Ty,
) -> Result<BasicValueEnum<'ctx>, crate::CodegenError> {
    match ty {
        Ty::Bool if value.is_int_value() => {
            let value = value.into_int_value();
            if value.get_type().get_bit_width() == 1 {
                Ok(value.into())
            } else {
                Ok(fn_ctx
                    .builder
                    .build_int_compare(
                        inkwell::IntPredicate::NE,
                        value,
                        value.get_type().const_zero(),
                        "ffi_bool",
                    )?
                    .into())
            }
        }
        Ty::Int if value.is_int_value() => {
            let value = value.into_int_value();
            if value.get_type().get_bit_width() < 64 {
                Ok(fn_ctx
                    .builder
                    .build_int_s_extend(value, fn_ctx.context.i64_type(), "ffi_int")?
                    .into())
            } else {
                Ok(value.into())
            }
        }
        Ty::Float if value.is_float_value() => {
            let value = value.into_float_value();
            if value.get_type().get_bit_width() < 64 {
                Ok(fn_ctx
                    .builder
                    .build_float_ext(value, fn_ctx.context.f64_type(), "ffi_float")?
                    .into())
            } else {
                Ok(value.into())
            }
        }
        _ => Ok(value),
    }
}

/// Argument ownership for a routed `arrays.*` op, used to decide which fresh
/// borrowed temporaries to drop after the call.
///
/// Only `push` moves its value argument into the array: the runtime deep-copies
/// string elements into a fresh handle it owns, but every other element type is
/// stored by value (the array adopts the same handle/pointer). For the element
/// types the array's drop loop later reclaims — the set mirrored in
/// `emit_drop_value` — that fresh temporary must not be dropped here, or the
/// stored element would be freed out from under the array. Strings and scalars
/// keep the previous borrowed behavior (an empty slice), so a fresh string temp
/// is still dropped once the array has copied it.
fn array_op_param_types(prop_name: &str, arg_values: &[TypedValue<'_>]) -> Vec<Ty> {
    if prop_name != "push" {
        return Vec::new();
    }
    let Some(array_arg) = arg_values.first() else {
        return Vec::new();
    };
    let elem_ty = array_elem_ty(&array_arg.ntsc_type);
    let element_is_moved = matches!(
        elem_ty,
        Ty::Array(_) | Ty::Class(_) | Ty::Option(_) | Ty::Result { .. } | Ty::Shared(_)
    );
    if !element_is_moved {
        return Vec::new();
    }
    vec![
        Ty::View(Box::new(array_arg.ntsc_type.clone()), false),
        elem_ty,
    ]
}

/// Coerce any Neutron value to the raw `i64` an adaptor bridge expects
/// (bools/ints sign- or zero-extended, floats bit-cast, handles as-is).
pub(crate) fn coerce_to_i64<'ctx>(
    fn_ctx: &FunctionContext<'ctx, '_>,
    val: BasicValueEnum<'ctx>,
) -> Result<inkwell::values::IntValue<'ctx>, crate::CodegenError> {
    let i64_ty = fn_ctx.context.i64_type();
    if val.is_int_value() {
        let iv = val.into_int_value();
        let width = iv.get_type().get_bit_width();
        if width == 1 {
            return Ok(fn_ctx
                .builder
                .build_int_z_extend(iv, i64_ty, "bool_to_i64")?);
        }
        if width != 64 {
            return Ok(fn_ctx
                .builder
                .build_int_s_extend_or_bit_cast(iv, i64_ty, "ext")?);
        }
        return Ok(iv);
    }
    if val.is_float_value() {
        let bits = fn_ctx
            .builder
            .build_bit_cast(val.into_float_value(), i64_ty, "f64_to_i64")?;
        return Ok(bits.into_int_value());
    }
    if val.is_pointer_value() {
        return Ok(fn_ctx.builder.build_ptr_to_int(
            val.into_pointer_value(),
            i64_ty,
            "ptr_to_i64",
        )?);
    }
    Ok(i64_ty.const_zero())
}

/// Lower a raw `i64` adaptor return to Neutron's value representation
/// using the manifest-declared return label: `bool` becomes i1 (`!= 0`),
/// `float` is bit-cast from the i64 bits, an `object[T]`/`result[object]`
/// return records its type for the enclosing declaration to track, and
/// everything else (handles, ints) already matches. Unmanifested calls
/// keep the historical string-handle view.
fn lower_rust_call_result<'ctx>(
    fn_ctx: &FunctionContext<'ctx, '_>,
    raw: BasicValueEnum<'ctx>,
    crate_name: &str,
    fn_name: &str,
) -> (BasicValueEnum<'ctx>, Ty) {
    let label = super::rust_return_label(crate_name, fn_name);
    // `object[T]` returns carry a handle; the enclosing declaration or
    // assignment picks up ownership from the call shape itself (see
    // `fresh_object_call`), so no global state is needed here.
    let ret_ty = match label.as_deref() {
        Some("bool" | "result[bool]") => Ty::Bool,
        Some("int" | "result[int]") => Ty::Int,
        Some("float" | "result[float]") => Ty::Float,
        Some("void") => Ty::Void,
        Some(label) if label.starts_with("object[") || label.starts_with("result[object[") => {
            Ty::String
        }
        // `option[object[T]]`: a registry handle, or the null handle for
        // `None` — opaque to the type system, checked against 0.
        Some(label) if label.starts_with("option[object[") => Ty::Any,
        Some(label) if matches!(label, "option[int]" | "option[bool]" | "option[float]") => {
            super::rust_option_scalar_ty(label)
                .map(|inner| Ty::Option(Box::new(inner)))
                .unwrap_or(Ty::Any)
        }
        // Collection bridges return array handles (`option`/`result`
        // wrappers are unwrapped by the bridge itself: null handle for
        // `None`, a throw for `Err`).
        Some(label) => super::rust_array_elem_ty(label).unwrap_or(Ty::String),
        _ => Ty::String,
    };
    lower_typed_rust_result(fn_ctx, raw, ret_ty)
}

pub(super) fn lower_typed_rust_result<'ctx>(
    fn_ctx: &FunctionContext<'ctx, '_>,
    raw: BasicValueEnum<'ctx>,
    ret_ty: Ty,
) -> (BasicValueEnum<'ctx>, Ty) {
    let lowered = match &ret_ty {
        Ty::Bool => {
            let raw = raw.into_int_value();
            fn_ctx
                .builder
                .build_int_compare(
                    inkwell::IntPredicate::NE,
                    raw,
                    fn_ctx.context.i64_type().const_zero(),
                    "rust_bool",
                )
                .unwrap()
                .into()
        }
        Ty::Float => fn_ctx
            .builder
            .build_bit_cast(raw, fn_ctx.context.f64_type(), "rust_f64")
            .unwrap(),
        _ => raw,
    };
    (lowered, ret_ty)
}

/// The type path inside an `object[T]` or `result[object[T]]` label.
pub(crate) fn rust_object_label_type(label: &str) -> Option<String> {
    if let Some(inner) = label
        .strip_prefix("object[")
        .and_then(|s| s.strip_suffix(']'))
    {
        return Some(inner.to_string());
    }
    if let Some(inner) = label
        .strip_prefix("option[object[")
        .and_then(|s| s.strip_suffix("]]"))
    {
        return Some(inner.to_string());
    }
    let inner = label
        .strip_prefix("result[object[")
        .and_then(|s| s.strip_suffix("]]"))?;
    Some(inner.to_string())
}

/// If `expr` is a call whose result is a fresh caller-owned object handle,
/// return its `(owning crate, type path)`. This covers Rust bridge calls
/// (`@crate.fn(..)` and `handle.method(..)`, including `await` callees, which
/// share the call shape) and user-function calls recorded in
/// [`super::user_function_object_return`] as returning such an object. Every
/// call site classifies through this one predicate, so a user object-returning
/// call is tracked and released exactly like a bridge call.
pub(crate) fn fresh_object_call(expr: &Expr) -> Option<(String, String)> {
    if let Expr::Grouping { expression, .. } = expr {
        return fresh_object_call(expression);
    }
    fresh_bridge_object_call(expr).or_else(|| user_object_call(expr))
}

/// A call to a user function recorded as returning a fresh owned object.
/// Separate from [`fresh_bridge_object_call`] so the pre-pass computing those
/// records can classify bridge calls without consulting the still-empty
/// global table.
fn user_object_call(expr: &Expr) -> Option<(String, String)> {
    if let Expr::Call { callee, .. } = expr
        && let Expr::Variable { name } = callee.as_ref()
    {
        return super::user_function_object_return(name.lexeme());
    }
    None
}

/// The bridge half of [`fresh_object_call`]: `@crate.fn(..)` and
/// `handle.method(..)` shapes resolved through the manifest and tracked
/// receiver types.
fn fresh_bridge_object_call(expr: &Expr) -> Option<(String, String)> {
    let callee = match expr {
        Expr::Call { callee, .. } => callee.as_ref(),
        other => other,
    };
    let (crate_name, bridge_name) = rust_call_target(callee)?;
    let label = super::rust_return_label(&crate_name, &bridge_name)?;
    let owner = super::rust_return_origin(&crate_name, &bridge_name).unwrap_or(crate_name);
    rust_object_label_type(&label).map(|type_path| (owner, type_path))
}

pub(crate) fn is_rust_array_call(callee: &Expr) -> bool {
    rust_call_target(callee)
        .and_then(|(crate_name, bridge_name)| super::rust_return_label(&crate_name, &bridge_name))
        .is_some_and(|label| super::rust_array_elem_ty(&label).is_some())
}

fn rust_call_target(callee: &Expr) -> Option<(String, String)> {
    if let Expr::Variable { name } = callee {
        let bare = name.lexeme().trim_start_matches('@');
        let krate = super::RUST_SELECTIVE_IMPORTS.with(|m| m.borrow().get(bare).cloned())?;
        let bridge = super::rust_path_name(&krate, bare).unwrap_or_else(|| bare.to_owned());
        return Some((krate, bridge));
    }
    if let Some((crate_name, bridge_name, _)) = rust_member_call_target(callee) {
        return Some((crate_name, bridge_name));
    }
    let Expr::Member { object, property } = callee else {
        return None;
    };
    let Expr::Variable { name } = object.as_ref() else {
        return None;
    };
    let (crate_name, type_path) = super::rust_object_var(name.lexeme())?;
    let (bridge_name, _) = super::rust_method(&crate_name, &type_path, property.lexeme())?;
    Some((crate_name, bridge_name))
}

/// Compute, for every free function, the fresh Rust object it hands back to
/// its caller. A function qualifies when a `return` yields a bridge object
/// call, a local bound to one, or a call to another object-returning
/// function; the last case is resolved to a fixpoint so a chain of forwarding
/// functions is fully classified. Imprecision here is safe — a missed
/// function only keeps the historical leak, never a double free (release
/// bridges no-op on foreign or stale handles).
pub(crate) fn compute_user_object_returns(program: &Program) -> HashMap<String, (String, String)> {
    let functions: Vec<(&str, &[Stmt])> = program
        .statements
        .iter()
        .filter_map(|stmt| match stmt {
            Stmt::Function { name, body, .. } => Some((name.lexeme(), body.as_slice())),
            _ => None,
        })
        .collect();

    let mut resolved: HashMap<String, (String, String)> = HashMap::new();
    loop {
        let mut changed = false;
        for (name, body) in &functions {
            if resolved.contains_key(*name) {
                continue;
            }
            if let Some(object) = function_returns_object(body, &resolved) {
                resolved.insert((*name).to_string(), object);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    resolved
}

// ── Exception-freedom analysis ──────────────────────────────────────────

thread_local! {
    /// Free functions whose bodies cannot leave a pending exception, so a
    /// call to one needs no poll afterwards. The poll is the only runtime
    /// work a call to a leaf numeric helper otherwise does, and in a tight
    /// recursive loop that compare-and-branch is a visible fraction of the
    /// loop body.
    static INFALLIBLE_FUNCTIONS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

pub(crate) fn set_infallible_functions(functions: HashSet<String>) {
    INFALLIBLE_FUNCTIONS.with(|current| *current.borrow_mut() = functions);
}

/// Whether calling `name` can leave an exception pending. Anything the
/// analysis did not classify is assumed able to throw.
pub(crate) fn is_infallible_function(name: &str) -> bool {
    !is_ffi_function(name) && INFALLIBLE_FUNCTIONS.with(|set| set.borrow().contains(name))
}

/// Compute the free functions that cannot leave a pending exception.
///
/// The analysis starts from "every free function is infallible" and removes
/// the ones whose body contains an operation that can throw. Shrinking from
/// the top yields the greatest fixpoint, which is the right choice for
/// recursion: a function that only calls itself and performs infallible
/// operations has no throw path at all.
pub(crate) fn compute_infallible_functions(
    program: &Program,
    overflow_traps: bool,
) -> HashSet<String> {
    let functions: Vec<FunctionSummary<'_>> = program
        .statements
        .iter()
        .filter_map(|stmt| match stmt {
            Stmt::Function {
                name,
                params,
                return_type,
                body,
                ..
            } => Some(FunctionSummary {
                name: name.lexeme(),
                params,
                returns_scalar: return_type.as_ref().is_some_and(|annotation| {
                    is_scalar_ty(type_annotation_to_ty(&Some(annotation.ty.clone())))
                }),
                body,
            }),
            _ => None,
        })
        .collect();

    let mut infallible: HashSet<String> = functions
        .iter()
        .map(|function| function.name.to_string())
        .collect();
    loop {
        let mut changed = false;
        for function in &functions {
            if !infallible.contains(function.name) {
                continue;
            }
            let scalars = scalar_bindings(function.params, function.body);
            let facts = BodyFacts {
                infallible: &infallible,
                scalars: &scalars,
                overflow_traps,
                returns_scalar: function.returns_scalar,
            };
            let safe = function
                .body
                .iter()
                .all(|statement| statement_is_infallible(statement, &facts));
            if !safe {
                infallible.remove(function.name);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    infallible
}

/// A free function the analysis examines, reduced to what decides whether its
/// body can leave an exception pending.
struct FunctionSummary<'a> {
    name: &'a str,
    params: &'a [FunctionParam],
    returns_scalar: bool,
    body: &'a [Stmt],
}

/// What the analysis knows about one function body while it walks it.
struct BodyFacts<'a> {
    infallible: &'a HashSet<String>,
    scalars: &'a HashSet<String>,
    overflow_traps: bool,
    returns_scalar: bool,
}

fn is_scalar_ty(ty: Ty) -> bool {
    matches!(ty, Ty::Int | Ty::Float | Ty::Bool)
}

/// Names this function binds to a plain scalar. Assigning to one only stores
/// a machine word, so it cannot run a destructor that throws; assigning to any
/// other local may.
fn scalar_bindings(params: &[FunctionParam], body: &[Stmt]) -> HashSet<String> {
    let mut declared: HashMap<String, bool> = HashMap::new();
    for param in params {
        let scalar = is_scalar_ty(type_annotation_to_ty(&param.type_annotation));
        let entry = declared
            .entry(param.name.lexeme().to_string())
            .or_insert(true);
        *entry = *entry && scalar;
    }
    for statement in body {
        collect_scalar_locals(statement, &mut declared);
    }
    declared
        .into_iter()
        .filter_map(|(name, scalar)| scalar.then_some(name))
        .collect()
}

fn collect_scalar_locals(statement: &Stmt, declared: &mut HashMap<String, bool>) {
    match statement {
        Stmt::Var {
            name,
            type_annotation,
            ..
        } => {
            let scalar = is_scalar_ty(type_annotation_to_ty(type_annotation));
            let entry = declared.entry(name.lexeme().to_string()).or_insert(true);
            *entry = *entry && scalar;
        }
        Stmt::Block { statements, .. } => {
            for statement in statements {
                collect_scalar_locals(statement, declared);
            }
        }
        Stmt::If {
            then_branch,
            elif_branches,
            else_branch,
            ..
        } => {
            collect_scalar_locals(then_branch, declared);
            for branch in elif_branches {
                collect_scalar_locals(&branch.body, declared);
            }
            if let Some(body) = else_branch {
                collect_scalar_locals(body, declared);
            }
        }
        Stmt::While { body, .. } => collect_scalar_locals(body, declared),
        _ => {}
    }
}

/// Whether `statement` can run to completion without leaving an exception
/// pending. Anything not listed here is assumed able to throw.
fn statement_is_infallible(statement: &Stmt, facts: &BodyFacts<'_>) -> bool {
    match statement {
        Stmt::Expression { expression } => expression_is_infallible(expression, facts),
        // A non-scalar local runs a destructor when its scope ends, and that
        // destructor may throw, so only plain scalars are safe here.
        Stmt::Var {
            name,
            initializer,
            view: None,
            is_static: false,
            ..
        } => {
            facts.scalars.contains(name.lexeme())
                && initializer
                    .as_ref()
                    .is_none_or(|value| expression_is_infallible(value, facts))
        }
        Stmt::Block { statements, .. } => statements
            .iter()
            .all(|statement| statement_is_infallible(statement, facts)),
        Stmt::If {
            condition,
            then_branch,
            elif_branches,
            else_branch,
        } => {
            expression_is_infallible(condition, facts)
                && statement_is_infallible(then_branch, facts)
                && elif_branches.iter().all(|branch| {
                    expression_is_infallible(&branch.condition, facts)
                        && statement_is_infallible(&branch.body, facts)
                })
                && else_branch
                    .as_ref()
                    .is_none_or(|body| statement_is_infallible(body, facts))
        }
        Stmt::While { condition, body } => {
            expression_is_infallible(condition, facts) && statement_is_infallible(body, facts)
        }
        // Handing a non-scalar back to the caller copies it, which allocates.
        Stmt::Return { value } => {
            facts.returns_scalar
                && value
                    .as_ref()
                    .is_none_or(|value| expression_is_infallible(value, facts))
        }
        Stmt::Break { .. } | Stmt::Continue { .. } => true,
        _ => false,
    }
}

/// Whether evaluating `expression` can throw. Bitwise, comparison and
/// control-flow operators cannot; arithmetic can only when this build traps
/// on overflow; and a call is only as safe as its target.
fn expression_is_infallible(expression: &Expr, facts: &BodyFacts<'_>) -> bool {
    let recurse = |expression: &Expr| expression_is_infallible(expression, facts);
    match expression {
        // A string literal interns a runtime handle, which allocates.
        Expr::Literal { value, .. } => matches!(
            value,
            LiteralValue::Nil | LiteralValue::Bool(_) | LiteralValue::Number(_)
        ),
        Expr::Variable { .. } | Expr::This { .. } => true,
        Expr::Grouping { expression, .. } => recurse(expression),
        Expr::Assign { name, value } => facts.scalars.contains(name.lexeme()) && recurse(value),
        Expr::Unary { op, right } => {
            let operand = recurse(right);
            match op.kind {
                TokenKind::Bang | TokenKind::Tilde => operand,
                TokenKind::Minus => operand && !facts.overflow_traps,
                _ => false,
            }
        }
        Expr::PostfixUnary { op, left } => {
            matches!(op.kind, TokenKind::PlusPlus | TokenKind::MinusMinus)
                && !facts.overflow_traps
                && recurse(left)
        }
        Expr::Binary { left, op, right } => {
            if !recurse(left) || !recurse(right) {
                return false;
            }
            match op.kind {
                TokenKind::Ampersand
                | TokenKind::Pipe
                | TokenKind::Caret
                | TokenKind::EqualEqual
                | TokenKind::BangEqual
                | TokenKind::Less
                | TokenKind::Greater
                | TokenKind::LessEqual
                | TokenKind::GreaterEqual => true,
                TokenKind::Plus | TokenKind::Minus | TokenKind::Star => !facts.overflow_traps,
                // An out-of-range shift amount throws in every build.
                TokenKind::LessLess | TokenKind::GreaterGreater => {
                    !facts.overflow_traps && constant_shift_amount(right).is_some()
                }
                _ => false,
            }
        }
        Expr::Ternary {
            condition,
            then_branch,
            else_branch,
        } => recurse(condition) && recurse(then_branch) && recurse(else_branch),
        // Only a direct call to a free function can be classified; anything
        // reached through a variable is a function pointer the analysis
        // cannot see through.
        Expr::Call {
            callee, arguments, ..
        } => {
            let Expr::Variable { name } = callee.as_ref() else {
                return false;
            };
            facts.infallible.contains(name.lexeme()) && arguments.iter().all(recurse)
        }
        _ => false,
    }
}

/// The shift amount of a literal `a << 3`, when it is in range.
fn constant_shift_amount(expression: &Expr) -> Option<i64> {
    let Expr::Literal {
        value: LiteralValue::Number(text),
        ..
    } = expression
    else {
        return None;
    };
    ntsc_ast::expr::parse_int_literal(text).filter(|amount| (0..64).contains(amount))
}

/// The fresh object `body` returns, if every information source available so
/// far (bridge calls, object-bound locals, already-resolved callees) proves
/// one of its `return`s transfers a caller-owned handle.
fn function_returns_object(
    body: &[Stmt],
    resolved: &HashMap<String, (String, String)>,
) -> Option<(String, String)> {
    let mut object_locals: HashMap<String, (String, String)> = HashMap::new();
    walk_stmts(body, &mut |stmt| {
        if let Stmt::Var {
            name,
            initializer: Some(init),
            ..
        } = stmt
            && let Some(object) =
                fresh_bridge_object_call(init).or_else(|| resolved_call_object(init, resolved))
        {
            object_locals.insert(name.lexeme().to_string(), object);
        }
    });

    let mut result = None;
    walk_stmts(body, &mut |stmt| {
        if result.is_none()
            && let Stmt::Return { value: Some(expr) } = stmt
        {
            result = resolve_object_return(expr, resolved, &object_locals);
        }
    });
    result
}

/// Resolve a returned expression to the fresh object it carries.
fn resolve_object_return(
    expr: &Expr,
    resolved: &HashMap<String, (String, String)>,
    object_locals: &HashMap<String, (String, String)>,
) -> Option<(String, String)> {
    if let Some(object) = fresh_bridge_object_call(expr) {
        return Some(object);
    }
    if let Some(object) = resolved_call_object(expr, resolved) {
        return Some(object);
    }
    if let Expr::Variable { name } = expr {
        return object_locals.get(name.lexeme()).cloned();
    }
    None
}

/// A call to a user function already known to return a fresh object.
fn resolved_call_object(
    expr: &Expr,
    resolved: &HashMap<String, (String, String)>,
) -> Option<(String, String)> {
    if let Expr::Call { callee, .. } = expr
        && let Expr::Variable { name } = callee.as_ref()
    {
        return resolved.get(name.lexeme()).cloned();
    }
    None
}

/// Visit every statement in `body` and its nested control-flow blocks, in
/// source order, without descending into nested item declarations. Mirrors
/// the recursion of [`super::escape::collect_class_drop_candidates`].
pub(super) fn walk_stmts(body: &[Stmt], visit: &mut dyn FnMut(&Stmt)) {
    for stmt in body {
        visit(stmt);
        match stmt {
            Stmt::Block { statements, .. } => walk_stmts(statements, visit),
            Stmt::If {
                then_branch,
                elif_branches,
                else_branch,
                ..
            } => {
                walk_stmts(std::slice::from_ref(then_branch), visit);
                for elif in elif_branches {
                    walk_stmts(std::slice::from_ref(&elif.body), visit);
                }
                if let Some(else_body) = else_branch {
                    walk_stmts(std::slice::from_ref(else_body), visit);
                }
            }
            Stmt::While { body, .. } | Stmt::DoWhile { body, .. } => {
                walk_stmts(std::slice::from_ref(body), visit);
            }
            Stmt::For { init, body, .. } => {
                if let Some(init_stmt) = init {
                    walk_stmts(std::slice::from_ref(init_stmt), visit);
                }
                walk_stmts(std::slice::from_ref(body), visit);
            }
            Stmt::ForIn { body, .. }
            | Stmt::ForAwait { body, .. }
            | Stmt::ChanRecvFor { body, .. } => {
                walk_stmts(std::slice::from_ref(body), visit);
            }
            Stmt::Match {
                cases,
                default_case,
                ..
            } => {
                for case in cases {
                    walk_stmts(std::slice::from_ref(&case.body), visit);
                }
                if let Some(default_body) = default_case {
                    walk_stmts(std::slice::from_ref(default_body), visit);
                }
            }
            Stmt::Try {
                try_block,
                catch_block,
                finally_block,
                ..
            } => {
                walk_stmts(std::slice::from_ref(try_block), visit);
                if let Some(catch) = catch_block {
                    walk_stmts(std::slice::from_ref(catch), visit);
                }
                if let Some(finally) = finally_block {
                    walk_stmts(std::slice::from_ref(finally), visit);
                }
            }
            Stmt::Retry {
                body, catch_block, ..
            } => {
                walk_stmts(std::slice::from_ref(body), visit);
                if let Some(catch) = catch_block {
                    walk_stmts(std::slice::from_ref(catch), visit);
                }
            }
            Stmt::Unsafe { body } => walk_stmts(std::slice::from_ref(body), visit),
            Stmt::Quiet { body, .. } => walk_stmts(std::slice::from_ref(body), visit),
            _ => {}
        }
    }
}

/// Return types for native stdlib calls. Element-dependent array operations
/// are emitted separately by the routed module handlers.
pub(crate) fn stdlib_return_ty(name: &str) -> Ty {
    if let Some((module, method)) = name
        .strip_prefix("ntsc_")
        .and_then(|name| name.split_once('_'))
        && let Some(signature) = ntsc_typeck::stdlib::signature(module, method)
    {
        return signature.return_type.ty();
    }
    match name {
        "ntsc_time_now" => Ty::Float,
        "ntsc_time_format" => Ty::String,
        "ntsc_time_sleep" => Ty::Void,

        "ntsc_term_native_is_tty" | "ntsc_term_native_poll_key" | "ntsc_term_native_key_ctrl" => {
            Ty::Bool
        }
        "ntsc_term_native_open" => Ty::Int,
        "ntsc_term_native_restore" => Ty::Bool,
        "ntsc_term_native_key_code" | "ntsc_term_native_key_character" => Ty::String,

        "ntsc_csv_parse" | "ntsc_csv_stringify" => Ty::String,

        "ntsc_testing_bench" => Ty::Float,

        "ntsc_http_get"
        | "ntsc_http_post"
        | "ntsc_http_put"
        | "ntsc_http_delete"
        | "ntsc_http_head"
        | "ntsc_http_patch"
        | "ntsc_http_request"
        | "ntsc_http_request_full"
        | "ntsc_http_get_range"
        | "ntsc_http_get_file"
        | "ntsc_http_download_with_progress"
        | "ntsc_http_concurrent_download" => Ty::String,
        "ntsc_http_status_code" => Ty::Int,

        "ntsc_crypto_base64_encode"
        | "ntsc_crypto_base64_decode"
        | "ntsc_crypto_sha256"
        | "ntsc_crypto_sha512"
        | "ntsc_crypto_sha384"
        | "ntsc_crypto_sha224"
        | "ntsc_crypto_md5"
        | "ntsc_crypto_hmac_sha256"
        | "ntsc_crypto_hmac_sha512"
        | "ntsc_crypto_hex_encode"
        | "ntsc_crypto_hex_decode"
        | "ntsc_crypto_random_bytes"
        | "ntsc_crypto_random_string"
        | "ntsc_crypto_xor_cipher"
        | "ntsc_crypto_file_sha256"
        | "ntsc_crypto_file_sha512" => Ty::String,
        "ntsc_crypto_verify_sha256" | "ntsc_crypto_verify_sha512" => Ty::Bool,

        "ntsc_collections_set_new"
        | "ntsc_collections_set_to_array"
        | "ntsc_collections_set_union"
        | "ntsc_collections_set_intersection"
        | "ntsc_collections_set_difference"
        | "ntsc_collections_stack_new"
        | "ntsc_collections_queue_new" => Ty::String,
        "ntsc_collections_set_add"
        | "ntsc_collections_set_has"
        | "ntsc_collections_set_remove"
        | "ntsc_collections_stack_push"
        | "ntsc_collections_stack_pop"
        | "ntsc_collections_stack_peek"
        | "ntsc_collections_stack_is_empty"
        | "ntsc_collections_queue_enqueue"
        | "ntsc_collections_queue_dequeue"
        | "ntsc_collections_queue_peek"
        | "ntsc_collections_queue_is_empty"
        | "ntsc_collections_channel_send" => Ty::Bool,
        "ntsc_collections_set_size"
        | "ntsc_collections_stack_size"
        | "ntsc_collections_queue_size"
        | "ntsc_collections_channel"
        | "ntsc_collections_channel_sender" => Ty::Int,
        "ntsc_collections_channel_recv" | "ntsc_collections_channel_try_recv" => Ty::String,
        "ntsc_collections_channel_close" => Ty::Void,

        "ntsc_regex_test" | "ntsc_regex_search" | "ntsc_regex_is_valid" => Ty::Bool,
        "ntsc_regex_find"
        | "ntsc_regex_find_all"
        | "ntsc_regex_replace"
        | "ntsc_regex_split"
        | "ntsc_regex_escape" => Ty::String,

        "ntsc_sort_binary_search" => Ty::Int,
        "ntsc_sort_stable_sort" => Ty::Array(Box::new(Ty::Any)),

        "ntsc_process_exec" | "ntsc_process_pid" | "ntsc_process_spawn_thread" => Ty::Int,
        "ntsc_process_exec_output" | "ntsc_process_spawn" => Ty::String,
        "ntsc_process_thread_join" => Ty::Bool,

        "ntsc_os_separator"
        | "ntsc_os_temp_dir"
        | "ntsc_os_temp_path"
        | "ntsc_os_temp_file"
        | "ntsc_os_getenv"
        | "ntsc_os_path_join"
        | "ntsc_os_path_dirname"
        | "ntsc_os_path_basename"
        | "ntsc_os_path_ext"
        | "ntsc_os_path_stem"
        | "ntsc_os_path_abs"
        | "ntsc_os_executable_path" => Ty::String,
        "ntsc_os_setenv"
        | "ntsc_os_unsetenv"
        | "ntsc_os_has_env"
        | "ntsc_os_is_abs"
        | "ntsc_os_file_unlock"
        | "ntsc_os_rename" => Ty::Bool,
        "ntsc_os_file_lock" => Ty::Int,

        "ntsc_io_stdin" | "ntsc_io_stdout" | "ntsc_io_stderr" | "ntsc_io_open"
        | "ntsc_io_write" | "ntsc_io_write_line" | "ntsc_io_tell" => Ty::Int,
        "ntsc_io_close" | "ntsc_io_flush" | "ntsc_io_eof" | "ntsc_io_seek" => Ty::Bool,
        "ntsc_io_input" | "ntsc_io_read" | "ntsc_io_read_line" | "ntsc_io_read_all" => Ty::String,

        "ntsc_net_tcp_connect"
        | "ntsc_net_tcp_listen"
        | "ntsc_net_local_port"
        | "ntsc_net_tcp_accept"
        | "ntsc_net_accept_poll"
        | "ntsc_net_send"
        | "ntsc_net_send_line"
        | "ntsc_net_udp_bind"
        | "ntsc_net_udp_send" => Ty::Int,
        "ntsc_net_recv" | "ntsc_net_recv_line" | "ntsc_net_udp_recv" => Ty::String,
        "ntsc_net_close" => Ty::Bool,

        "ntsc_encoding_base64_encode"
        | "ntsc_encoding_base64_decode"
        | "ntsc_encoding_hex_encode"
        | "ntsc_encoding_hex_decode" => Ty::String,
        "ntsc_encoding_utf8_valid" => Ty::Bool,

        "ntsc_hash_sha256" => Ty::String,
        "ntsc_hash_crc32" => Ty::Int,

        "ntsc_slices_of" | "ntsc_slices_sub" => Ty::Slice(Box::new(Ty::Any)),
        "ntsc_slices_length" | "ntsc_slices_get" => Ty::Int,
        "ntsc_slices_to_array" => Ty::Array(Box::new(Ty::Any)),
        "ntsc_slices_set" | "ntsc_slices_fill" | "ntsc_slices_copy_from" | "ntsc_slices_equal" => {
            Ty::Bool
        }

        "ntsc_memory_alloc" | "ntsc_memory_offset" => Ty::Pointer,
        "ntsc_memory_load8" | "ntsc_memory_load64" => Ty::Int,
        "ntsc_memory_store8" | "ntsc_memory_store64" => Ty::Bool,

        "ntsc_random_seed" | "ntsc_random_bool" => Ty::Bool,
        "ntsc_random_int" | "ntsc_random_weighted" => Ty::Int,
        "ntsc_random_float" => Ty::Float,
        "ntsc_random_shuffle" => Ty::Array(Box::new(Ty::Any)),

        // ── paths module ─────────────────────────────────────────────────
        "ntsc_paths_join"
        | "ntsc_paths_parent"
        | "ntsc_paths_file_name"
        | "ntsc_paths_extension"
        | "ntsc_paths_with_extension"
        | "ntsc_paths_stem"
        | "ntsc_paths_absolute"
        | "ntsc_paths_relative"
        | "ntsc_paths_components"
        | "ntsc_paths_normalize" => Ty::String,
        "ntsc_paths_is_absolute" => Ty::Bool,

        // ── glob module ──────────────────────────────────────────────────
        "ntsc_glob_matches" | "ntsc_glob_is_match" => Ty::Bool,
        "ntsc_glob_find" => Ty::String,

        // ── archive module ───────────────────────────────────────────────
        "ntsc_archive_extract_tar_gz"
        | "ntsc_archive_extract_tar"
        | "ntsc_archive_extract_zip"
        | "ntsc_archive_list_tar"
        | "ntsc_archive_list_zip" => Ty::String,

        _ => Ty::Any,
    }
}

/// Emit call arguments, expanding `...array` spread arguments into one
/// element per array entry.
pub(crate) fn emit_call_arguments<'ctx>(
    fn_ctx: &mut FunctionContext<'ctx, '_>,
    arguments: &[Expr],
) -> Result<Vec<TypedValue<'ctx>>, crate::CodegenError> {
    let mut values = Vec::new();
    for argument in arguments {
        if let Expr::Spread { value, .. } = argument {
            values.extend(emit_spread_elements(fn_ctx, value)?);
        } else {
            values.push(emit_expression(fn_ctx, argument)?);
        }
    }
    Ok(values)
}

/// Emit the elements of a spread argument. The argument list of a call has a
/// statically known arity, so spread only works when the operand is an array
/// literal whose length is known at compile time; each element is then
/// emitted as a regular argument.
pub(crate) fn emit_spread_elements<'ctx>(
    fn_ctx: &mut FunctionContext<'ctx, '_>,
    value: &Expr,
) -> Result<Vec<TypedValue<'ctx>>, crate::CodegenError> {
    let Expr::ArrayLiteral { elements, .. } = value else {
        return Err(crate::CodegenError::LLVMError(
            "spread requires an array literal `...[...]`".into(),
        ));
    };
    elements
        .iter()
        .map(|e| emit_expression(fn_ctx, e))
        .collect()
}

/// Unroll array-literal spreads in an argument list into their element
/// expressions, so the argument count seen by ownership transfer matches the
/// number of evaluated values. Non-literal spreads are left untouched and
/// handled at emit time by `emit_spread_elements`.
pub(crate) fn flatten_call_arguments(arguments: &[Expr]) -> Vec<Expr> {
    let mut flat = Vec::new();
    for argument in arguments {
        match argument {
            Expr::Spread { value, .. } => match &**value {
                Expr::ArrayLiteral { elements, .. } => {
                    flat.extend(flatten_call_arguments(elements));
                }
                _ => flat.push(argument.clone()),
            },
            _ => flat.push(argument.clone()),
        }
    }
    flat
}

pub(crate) fn flatten_array_elements(elements: &[Expr]) -> Result<Vec<&Expr>, crate::CodegenError> {
    let mut flat = Vec::new();
    for element in elements {
        match element {
            Expr::Spread { value, .. } => match &**value {
                Expr::ArrayLiteral {
                    elements: inner, ..
                } => {
                    flat.extend(flatten_array_elements(inner)?);
                }
                _ => {
                    return Err(crate::CodegenError::LLVMError(
                        "spread requires an array literal `...[...]`".into(),
                    ));
                }
            },
            _ => flat.push(element),
        }
    }
    Ok(flat)
}

pub(super) struct RustArguments<'ctx> {
    abi: Vec<BasicMetadataValueEnum<'ctx>>,
    scoped: Vec<BasicValueEnum<'ctx>>,
}

impl<'ctx> RustArguments<'ctx> {
    pub(super) fn call(
        self,
        ctx: &FunctionContext<'ctx, '_>,
        target: FunctionValue<'ctx>,
    ) -> Result<inkwell::values::CallSiteValue<'ctx>, crate::CodegenError> {
        let result = ctx.builder.build_call(target, &self.abi, "rust_call")?;
        for key in self.scoped {
            ctx.builder.build_call(
                ctx.module.get_function("ntsc_callback_i64_end").unwrap(),
                &[key.into()],
                "",
            )?;
        }
        Ok(result)
    }
}

/// Adapt the runtime's two-word scoped entry point to a statically typed lambda.
fn packed_callback<'ctx>(
    ctx: &FunctionContext<'ctx, '_>,
    target: FunctionValue<'ctx>,
    params: &[Ty],
    result: &Ty,
    captured: bool,
) -> Result<FunctionValue<'ctx>, crate::CodegenError> {
    let word = ctx.context.i64_type();
    let ptr = ctx.context.ptr_type(AddressSpace::default());
    let abi = if captured {
        word.fn_type(&[word.into(), ptr.into()], false)
    } else {
        word.fn_type(&[word.into()], false)
    };
    let thunk = ctx.module.add_function(
        "__ntsc_rust_callback",
        abi,
        Some(inkwell::module::Linkage::Internal),
    );
    let builder = ctx.context.create_builder();
    builder.position_at_end(ctx.context.append_basic_block(thunk, "entry"));
    let frame = thunk.get_nth_param(0).unwrap();
    let mut args = Vec::new();
    let get = ctx.module.get_function("ntsc_array_get").unwrap();
    for (i, ty) in params.iter().enumerate() {
        let raw = builder
            .build_call(
                get,
                &[frame.into(), word.const_int(i as u64, false).into()],
                "slot",
            )?
            .try_as_basic_value()
            .basic()
            .unwrap()
            .into_int_value();
        let arg: BasicValueEnum<'ctx> = match ty {
            Ty::Bool => builder
                .build_int_compare(IntPredicate::NE, raw, word.const_zero(), "boolean")?
                .into(),
            Ty::Float => builder.build_bit_cast(raw, ctx.context.f64_type(), "number")?,
            // The Rust caller drops its temporary text after invoke. Lambda
            // parameters own their strings and release them on every exit.
            Ty::String => builder
                .build_call(
                    ctx.module.get_function("ntsc_string_clone").unwrap(),
                    &[raw.into()],
                    "text",
                )?
                .try_as_basic_value()
                .basic()
                .unwrap(),
            Ty::Int => raw.into(),
            _ => unreachable!("validated callback input"),
        };
        args.push(arg.into());
    }
    if captured {
        args.push(thunk.get_nth_param(1).unwrap().into());
    }
    let call = builder
        .build_call(target, &args, "callback")?
        .try_as_basic_value()
        .basic();
    let output = match result {
        Ty::Void => word.const_zero(),
        Ty::Bool => builder.build_int_z_extend(call.unwrap().into_int_value(), word, "boolean")?,
        Ty::Float => builder
            .build_bit_cast(call.unwrap().into_float_value(), word, "bits")?
            .into_int_value(),
        Ty::String | Ty::Int => call.unwrap().into_int_value(),
        _ => unreachable!("validated callback output"),
    };
    builder.build_return(Some(&output))?;
    Ok(thunk)
}

pub(super) fn rust_abi_arguments<'ctx>(
    fn_ctx: &mut FunctionContext<'ctx, '_>,
    krate: &str,
    bridge: &str,
    expressions: &[Expr],
    values: &[TypedValue<'ctx>],
    receiver: bool,
) -> Result<RustArguments<'ctx>, crate::CodegenError> {
    let callbacks = super::RUST_CALLBACK_ARGS
        .with(|m| m.borrow().get(&super::table_key(krate, bridge)).cloned());
    let offset = usize::from(receiver);
    if callbacks
        .as_ref()
        .is_some_and(|(arity, _)| *arity != values.len() + offset)
    {
        return Err(crate::CodegenError::LLVMError(format!(
            "wrong argument count for Rust callback API `{bridge}`"
        )));
    }
    let mut scoped = Vec::new();
    let mut abi = Vec::with_capacity(values.len());
    for (i, value) in values.iter().enumerate() {
        let position = i + offset;
        let Some(required) = callbacks
            .as_ref()
            .and_then(|(_, positions)| positions.get(&position))
        else {
            abi.push(coerce_to_i64(fn_ctx, value.value)?.into());
            continue;
        };
        let callable = match expressions.get(i) {
            Some(Expr::Lambda { .. }) => true,
            Some(Expr::Variable { name }) => function_reference(fn_ctx, name.lexeme())
                .is_some_and(|declared| declared.value == value.value),
            _ => false,
        };
        let persistent = required.persistent;
        let required = &required.signature;
        if !callable || &value.ntsc_type != required {
            return Err(crate::CodegenError::LLVMError(format!(
                "argument {} to `{bridge}` requires a Neutron lambda or named function of type {required}",
                position + 1
            )));
        }
        let Ty::Function {
            params,
            return_type,
        } = required
        else {
            unreachable!()
        };
        let pointer = value.value.into_pointer_value();
        let environment = fn_ctx.callback_envs.get(&pointer);
        let direct = params.as_slice() == [Ty::Int] && **return_type == Ty::Int;
        let entry = if direct {
            pointer
        } else {
            let target = pointer
                .get_name()
                .to_str()
                .ok()
                .and_then(|name| fn_ctx.module.get_function(name))
                .ok_or_else(|| {
                    crate::CodegenError::LLVMError("missing Rust callback lambda".into())
                })?;
            packed_callback(fn_ctx, target, params, return_type, environment.is_some())?
                .as_global_value()
                .as_pointer_value()
        };
        let (symbol, registration_args) = if let Some((env, kinds)) = environment {
            if persistent {
                let layout = fn_ctx
                    .builder
                    .build_global_string_ptr(kinds, "capture_types")?;
                let count = fn_ctx
                    .context
                    .i64_type()
                    .const_int(kinds.len() as u64, false);
                (
                    "ntsc_callback_i64_own",
                    vec![
                        entry.into(),
                        (*env).into(),
                        layout.as_pointer_value().into(),
                        count.into(),
                    ],
                )
            } else {
                ("ntsc_callback_i64_scope", vec![entry.into(), (*env).into()])
            }
        } else {
            ("ntsc_callback_i64_register", vec![entry.into()])
        };
        let register = fn_ctx.module.get_function(symbol).ok_or_else(|| {
            crate::CodegenError::LLVMError(format!("missing runtime function `{symbol}`"))
        })?;
        let registered =
            fn_ctx
                .builder
                .build_call(register, &registration_args, "registered_callback")?;
        let key = call_result_to_value(fn_ctx, &registered);
        if environment.is_some() {
            scoped.push(key);
        }
        abi.push(key.into());
    }
    Ok(RustArguments { abi, scoped })
}

pub(super) fn select_call_bridge(
    crate_name: &str,
    name: &str,
    args: &[Expr],
    values: &[TypedValue<'_>],
    receiver: bool,
) -> Result<String, crate::CodegenError> {
    let offset = usize::from(receiver);
    super::select_rust_bridge(crate_name, name, args.len() + offset, |position| {
        let i = position.checked_sub(offset)?;
        let expr = args.get(i)?;
        if fresh_object_call(expr).is_some()
            || matches!(expr, Expr::Variable { name } if super::rust_object_var(name.lexeme()).is_some())
        {
            return None;
        }
        Some(values.get(i)?.ntsc_type.clone())
    })
}

pub(super) fn rust_member_call_target(callee: &Expr) -> Option<(String, String, String)> {
    fn collect_path<'a>(expr: &'a Expr, segments: &mut Vec<&'a str>) -> Option<&'a str> {
        match expr {
            Expr::Variable { name } => Some(name.lexeme()),
            Expr::Member { object, property } => {
                let root = collect_path(object, segments)?;
                segments.push(property.lexeme());
                Some(root)
            }
            _ => None,
        }
    }

    let mut segments = Vec::new();
    let root = collect_path(callee, &mut segments)?;
    if segments.is_empty() {
        return None;
    }
    let namespace = root.trim_start_matches('@');
    let crate_name =
        super::RUST_CRATE_NAMESPACES.with(|map| map.borrow().get(namespace).cloned())?;
    let path = segments.join("::");
    let bridge_name = super::rust_path_name(&crate_name, &path)
        .or_else(|| (segments.len() == 1).then(|| segments[0].to_string()))?;
    Some((crate_name, bridge_name, path))
}

/// The payload-carrying enum variant a call head constructs, if any.
fn enum_call_target<'ctx>(
    fn_ctx: &FunctionContext<'ctx, '_>,
    callee: &Expr,
) -> Option<(String, String)> {
    match callee {
        Expr::Member { object, property } => {
            let Expr::Variable { name } = &**object else {
                return None;
            };
            let enum_name = name.lexeme();
            if !super::enum_cell::is_payload_enum(enum_name) {
                return None;
            }
            super::enum_cell::variant_payloads(enum_name, property.lexeme())?;
            Some((enum_name.to_string(), property.lexeme().to_string()))
        }
        Expr::Variable { name } => {
            if fn_ctx.module.get_function(name.lexeme()).is_some() {
                return None;
            }
            let enum_name =
                super::ENUM_VARIANT_OWNERS.with(|map| map.borrow().get(name.lexeme()).cloned())?;
            Some((enum_name, name.lexeme().to_string()))
        }
        _ => None,
    }
}

pub(super) fn allow_rust_callbacks(
    ctx: &mut FunctionContext<'_, '_>,
    krate: &str,
    bridge: &str,
    arguments: &[Expr],
    offset: usize,
) {
    RUST_CALLBACK_ARGS.with_borrow(|table| {
        if let Some((_, indices)) = table.get(&table_key(krate, bridge)) {
            for (i, arg) in arguments.iter().enumerate() {
                if indices.contains_key(&(i + offset))
                    && let Expr::Lambda { span, .. } = arg
                {
                    ctx.allowed_callbacks.push(*span);
                }
            }
        }
    });
}

pub(crate) fn emit_call<'ctx>(
    fn_ctx: &mut FunctionContext<'ctx, '_>,
    callee: &Expr,
    arguments: &[Expr],
) -> Result<TypedValue<'ctx>, crate::CodegenError> {
    let saved = std::mem::take(&mut fn_ctx.allowed_callbacks);
    if arguments
        .iter()
        .any(|arg| matches!(arg, Expr::Lambda { .. }))
        && let Some((krate, bridge)) = rust_call_target(callee)
        && !super::rust_async(&krate, &bridge)
    {
        let offset = usize::from(
            matches!(callee, Expr::Member { object, .. } if matches!(object.as_ref(), Expr::Variable { name } if fn_ctx.lookup_var(name.lexeme()).is_some())),
        );
        allow_rust_callbacks(fn_ctx, &krate, &bridge, arguments, offset);
    }
    let result = emit_call_inner(fn_ctx, callee, arguments);
    fn_ctx.allowed_callbacks = saved;
    result
}

fn emit_call_inner<'ctx>(
    fn_ctx: &mut FunctionContext<'ctx, '_>,
    callee: &Expr,
    arguments: &[Expr],
) -> Result<TypedValue<'ctx>, crate::CodegenError> {
    let arguments = flatten_call_arguments(arguments);

    // `Shape.Circle(1.0)` / `Circle(1.0)` constructs a payload enum cell.
    // A declared function of the same name shadows a bare variant.
    if let Some((enum_name, variant)) = enum_call_target(fn_ctx, callee) {
        let values = emit_call_arguments(fn_ctx, &arguments)?;
        return super::enum_cell::box_enum_value(fn_ctx, &enum_name, &variant, &arguments, &values);
    }

    // `memory.raw_address(reference)` reinterprets a checked reference as a
    // raw pointer. Both are the same machine address, so this only changes
    // the static type; the type checker restricts it to `unsafe` blocks.
    if let Expr::Member { object, property } = callee
        && let Expr::Variable { name } = object.as_ref()
        && name.lexeme() == "memory"
        && property.lexeme() == "raw_address"
    {
        let argument = arguments.first().ok_or_else(|| {
            crate::CodegenError::LLVMError("memory.raw_address expects 1 argument".into())
        })?;
        let tv = emit_expression(fn_ctx, argument)?;
        return match &tv.ntsc_type {
            Ty::Ref(inner, mutable) => Ok(TypedValue::new(
                tv.value,
                Ty::RawPointer(inner.clone(), *mutable),
            )),
            Ty::Own(inner) => Ok(TypedValue::new(
                tv.value,
                Ty::RawPointer(inner.clone(), true),
            )),
            other => Err(crate::CodegenError::LLVMError(format!(
                "memory.raw_address expects a reference, got `{other}`"
            ))),
        };
    }

    // Raw-pointer arithmetic and retyping. All three are gated on `unsafe`
    // by the type checker and operate on the machine address directly.
    if let Expr::Member { object, property } = callee
        && let Expr::Variable { name } = object.as_ref()
        && name.lexeme() == "memory"
    {
        match property.lexeme() {
            "null_address" => {
                return Ok(TypedValue::new(
                    fn_ctx
                        .context
                        .ptr_type(AddressSpace::default())
                        .const_null()
                        .into(),
                    Ty::RawPointer(Box::new(Ty::Any), true),
                ));
            }
            "pointer_cast" => {
                let argument = arguments.first().ok_or_else(|| {
                    crate::CodegenError::LLVMError("memory.pointer_cast expects 1 argument".into())
                })?;
                let value = emit_expression(fn_ctx, argument)?;
                return Ok(TypedValue::new(
                    value.value,
                    Ty::RawPointer(Box::new(Ty::Any), true),
                ));
            }
            "pointer_offset" => {
                let target = arguments.first().ok_or_else(|| {
                    crate::CodegenError::LLVMError(
                        "memory.pointer_offset expects 2 arguments".into(),
                    )
                })?;
                let offset = arguments.get(1).ok_or_else(|| {
                    crate::CodegenError::LLVMError(
                        "memory.pointer_offset expects 2 arguments".into(),
                    )
                })?;
                let value = emit_expression(fn_ctx, target)?;
                let index = emit_expression(fn_ctx, offset)?;
                let index = coerce_to_i64(fn_ctx, index.value)?;
                let (inner, mutable) = match &value.ntsc_type {
                    Ty::RawPointer(inner, mutable) => (inner.clone(), *mutable),
                    other => {
                        return Err(crate::CodegenError::LLVMError(format!(
                            "memory.pointer_offset expects a raw pointer, got `{other}`"
                        )));
                    }
                };
                let pointee = ty_to_llvm(&inner, fn_ctx.context);
                // SAFETY: `pointee` is the type the pointer was created
                // for and `index` is an i64 GEP operand, so the computed
                // address stays inside the same allocation type.
                let offset_value = unsafe {
                    fn_ctx.builder.build_gep(
                        pointee,
                        value.value.into_pointer_value(),
                        &[index],
                        "pointer_offset",
                    )?
                };
                return Ok(TypedValue::new(
                    offset_value.into(),
                    Ty::RawPointer(inner, mutable),
                ));
            }
            _ => {}
        }
    }

    if let Expr::Variable { name } = callee {
        let name_str = name.lexeme();

        // `wait_any(a, b)` / `wait_all(a, b)` — concurrent execution of two
        // inline async blocks. Each argument must be an `Expr::AsyncBlock`.
        // Handled BEFORE emit_call_arguments to avoid evaluating the blocks
        // as regular expressions.
        if name_str == "wait_any" || name_str == "wait_all" {
            if arguments.len() != 2 {
                return Err(crate::CodegenError::LLVMError(format!(
                    "{name_str} expects exactly 2 arguments"
                )));
            }
            let anon_blocks = fn_ctx.block_span_to_name.clone().unwrap_or_default();
            let mut handles = Vec::new();
            let mut poll_fns = Vec::new();
            for arg in &arguments {
                let anon_name = match arg {
                    Expr::AsyncBlock { span, .. } => {
                        anon_blocks.get(&span.start).ok_or_else(|| {
                            crate::CodegenError::LLVMError(
                                "internal: async block not found in block_span_to_name".into(),
                            )
                        })?
                    }
                    _ => {
                        return Err(crate::CodegenError::LLVMError(format!(
                            "{name_str} arguments must be inline async blocks"
                        )));
                    }
                };
                let struct_name = format!("ntsc_future_{anon_name}");
                let future_ty = fn_ctx.module.get_struct_type(&struct_name).ok_or_else(|| {
                    crate::CodegenError::LLVMError(format!(
                        "internal: async block future struct {struct_name} not declared"
                    ))
                })?;
                let future_size = future_ty.size_of().ok_or_else(|| {
                    crate::CodegenError::LLVMError(format!("internal: {struct_name} has no size"))
                })?;
                let future_ptr = fn_ctx
                    .builder
                    .build_alloca(future_ty, &format!("{name_str}_future"))?;
                let zero = fn_ctx.context.i8_type().const_zero();
                fn_ctx
                    .builder
                    .build_memset(future_ptr, 1, zero, future_size)?;
                let state_ptr =
                    fn_ctx
                        .builder
                        .build_struct_gep(future_ty, future_ptr, 0, "state_ptr")?;
                fn_ctx
                    .builder
                    .build_store(state_ptr, fn_ctx.context.i32_type().const_int(0, false))?;
                let poll_name = format!("ntsc_future_{anon_name}_poll");
                let poll_fn_val = fn_ctx.module.get_function(&poll_name).ok_or_else(|| {
                    crate::CodegenError::LLVMError(format!(
                        "internal: poll function {poll_name} not declared"
                    ))
                })?;
                let poll_ptr = poll_fn_val.as_global_value().as_pointer_value();
                let poll_i8 = fn_ctx.builder.build_pointer_cast(
                    poll_ptr,
                    fn_ctx.context.ptr_type(AddressSpace::default()),
                    &format!("{name_str}_poll_fn"),
                )?;
                let handle = fn_ctx.builder.build_ptr_to_int(
                    future_ptr,
                    fn_ctx.context.i64_type(),
                    &format!("{name_str}_handle"),
                )?;
                handles.push(handle);
                poll_fns.push(poll_i8);
            }
            let runtime_fn_name = if name_str == "wait_any" {
                "ntsc_async_wait_any"
            } else {
                "ntsc_async_wait_all"
            };
            let runtime_fn = fn_ctx.module.get_function(runtime_fn_name).ok_or_else(|| {
                crate::CodegenError::LLVMError(format!("{runtime_fn_name} not declared"))
            })?;
            let result_handle = fn_ctx.builder.build_call(
                runtime_fn,
                &[
                    poll_fns[0].into(),
                    handles[0].into(),
                    poll_fns[1].into(),
                    handles[1].into(),
                ],
                &format!("{name_str}_result"),
            )?;

            // A throw inside one of the branches sets the thread-local
            // pending-exception flag.  Inside async poll functions
            // `exception_checks` is off, so temporarily enable it to
            // propagate the exception to the enclosing try/catch.
            let saved_exc = fn_ctx.exception_checks;
            fn_ctx.exception_checks = true;
            fn_ctx.emit_pending_exception_check()?;
            fn_ctx.exception_checks = saved_exc;

            let winner_handle = call_result_to_value(fn_ctx, &result_handle).into_int_value();

            // Read the result from the winning future's result field.
            let winner_ptr = fn_ctx.builder.build_int_to_ptr(
                winner_handle,
                fn_ctx.context.ptr_type(AddressSpace::default()),
                "winner_ptr",
            )?;
            // Determine the result type from the first block's return type.
            let result_ty = match &arguments[0] {
                Expr::AsyncBlock {
                    return_type: Some(rt),
                    ..
                } => type_annotation_to_ty(&Some(rt.ty.clone())),
                _ => Ty::Void,
            };
            if result_ty == Ty::Void {
                return Ok(TypedValue::new(
                    fn_ctx.context.i8_type().const_zero().into(),
                    Ty::Void,
                ));
            }
            let struct_name = format!(
                "ntsc_future_{}",
                anon_blocks.get(&arguments[0].span().start).unwrap()
            );
            let future_ty = fn_ctx.module.get_struct_type(&struct_name).ok_or_else(|| {
                crate::CodegenError::LLVMError(format!(
                    "internal: future struct {struct_name} not declared"
                ))
            })?;
            let result_field =
                fn_ctx
                    .builder
                    .build_struct_gep(future_ty, winner_ptr, 1, "result_ptr")?;
            let result_val = fn_ctx.builder.build_load(
                ty_to_llvm(&result_ty, fn_ctx.context),
                result_field,
                "result_val",
            )?;
            return Ok(TypedValue::new(result_val, result_ty));
        }

        let arg_values = emit_call_arguments(fn_ctx, &arguments)?;

        // `alloc(value)` moves its argument into an owning allocation.
        if name_str == "alloc" {
            let value = arg_values
                .into_iter()
                .next()
                .ok_or_else(|| crate::CodegenError::LLVMError("alloc expects 1 argument".into()))?;
            acquire_class_value(fn_ctx, &arguments[0], &value)?;
            return emit_box_value(fn_ctx, value);
        }

        // `Ok(v)` / `Err(e)` build a fresh result cell owning their payload;
        // a bare-variable payload moves in and its slot is nulled. A user
        // definition of the same name (e.g. an enum variant's constructor)
        // shadows the builtin and keeps the ordinary call flow.
        if matches!(name_str, "Ok" | "Err") && fn_ctx.module.get_function(name_str).is_none() {
            if arguments.len() != 1 {
                return Err(crate::CodegenError::LLVMError(format!(
                    "{name_str} expects 1 argument"
                )));
            }
            let want_ok = name_str == "Ok";
            let payload_ty = arg_values[0].ntsc_type.clone();
            let ok_ty = if want_ok { payload_ty.clone() } else { Ty::Any };
            let err_ty = if want_ok {
                Ty::String
            } else {
                payload_ty.clone()
            };

            // The cell owns its payload: a bare owned variable moves out of
            // its slot, a fresh temporary is adopted as is, and a borrowed
            // value is copied. Dropping a fresh temporary after storing it
            // would leave the cell holding a freed handle.
            let mut payload = arg_values[0].clone();
            let mut moved = false;
            if let Expr::Variable { name } = &arguments[0]
                && ty_is_owned_handle(&payload_ty)
            {
                fn_ctx.null_var_slot(name.lexeme());
                acquire_class_value(fn_ctx, &arguments[0], &payload)?;
                moved = true;
            }
            if !moved
                && !expr_is_fresh(fn_ctx, &arguments[0], &arg_values[0])
                && !expr_is_string_literal(&arguments[0])
            {
                payload = copy_owned_value(fn_ctx, &arg_values[0])?;
            }

            let boxed =
                box_result_value(fn_ctx, &ok_ty, &err_ty, &arguments[0], &payload, want_ok)?;
            return Ok(boxed);
        }

        if name_str == "say" {
            let converted = if arguments.is_empty() {
                return Err(crate::CodegenError::LLVMError(
                    "say expects 1 argument".into(),
                ));
            } else {
                convert_to_string(fn_ctx, &arg_values[0])?
            };

            let say_fn = fn_ctx
                .module
                .get_function("ntsc_say")
                .ok_or_else(|| crate::CodegenError::LLVMError("ntsc_say not declared".into()))?;

            let handle = converted.value.into_int_value();
            fn_ctx.builder.build_call(
                say_fn,
                &[BasicMetadataValueEnum::IntValue(handle)],
                "say_call",
            )?;

            // `ntsc_say` borrows the string: when the argument needed a
            // conversion (`say(some_bool)`), the fresh converted string is
            // released after printing.
            let needs_drop = matches!(
                super::helper::peel_view(arg_values[0].clone()).ntsc_type,
                Ty::Int | Ty::Float | Ty::Bool
            );
            if needs_drop {
                emit_drop_value(fn_ctx, &converted)?;
            }

            emit_drop_borrowed_fresh_args(fn_ctx, &arguments, &arg_values, &[])?;

            return Ok(TypedValue::new(
                fn_ctx.context.i8_type().const_zero().into(),
                Ty::Void,
            ));
        }

        let bare = name_str.trim_start_matches('@').to_string();
        if let Some(crate_name) =
            super::RUST_SELECTIVE_IMPORTS.with(|m| m.borrow().get(&bare).cloned())
        {
            let path = super::rust_path_name(&crate_name, &bare).unwrap_or(bare);
            let bare = select_call_bridge(&crate_name, &path, &arguments, &arg_values, false)?;
            if super::rust_async(&crate_name, &bare) {
                return Err(crate::CodegenError::LLVMError(format!(
                    "Rust bridge `{bare}` requires await"
                )));
            }
            let crate_escaped = crate_name.replace('-', "_");
            let symbol = format!("ntsc_adaptor_{}_{}", crate_escaped, bare);
            let i64_ty = fn_ctx.context.i64_type();
            let param_tys: Vec<inkwell::types::BasicMetadataTypeEnum> =
                arg_values.iter().map(|_| i64_ty.into()).collect();
            let fn_ty = i64_ty.fn_type(&param_tys, false);
            let fn_val = fn_ctx.module.get_function(&symbol).unwrap_or_else(|| {
                fn_ctx
                    .module
                    .add_function(&symbol, fn_ty, Some(inkwell::module::Linkage::External))
            });
            let llvm_args =
                rust_abi_arguments(fn_ctx, &crate_name, &bare, &arguments, &arg_values, false)?;
            let result = llvm_args.call(fn_ctx, fn_val)?;
            let ret_val = call_result_to_value(fn_ctx, &result);
            emit_drop_borrowed_fresh_args(fn_ctx, &arguments, &arg_values, &[])?;
            super::share_object_call_args(
                fn_ctx,
                &super::ObjectCallee::Foreign,
                &arguments,
                &arg_values,
            )?;
            fn_ctx.emit_pending_exception_check()?;
            let ret_val = lower_rust_call_result(fn_ctx, ret_val, &crate_name, &bare);
            return Ok(TypedValue::new(ret_val.0, ret_val.1));
        }

        let var_fn_info = fn_ctx
            .lookup_var(name_str)
            .map(|(p, t)| (p, t.clone()))
            .filter(|(_, t)| matches!(t, Ty::Function { .. }));
        if let Some((_ptr, fn_ty)) = var_fn_info
            && let Ty::Function {
                params,
                return_type,
            } = fn_ty
            && let Some(fn_val) = fn_ctx.module.get_function(name_str)
        {
            let prepared = prepare_call_args(fn_ctx, &arguments, &arg_values, &params)?;
            let mut llvm_args: Vec<BasicMetadataValueEnum<'ctx>> = Vec::new();
            for (arg_val, param_ty) in prepared.iter().zip(params.iter()) {
                llvm_args.push(
                    coerce_value(fn_ctx, arg_val.clone(), param_ty)?
                        .value
                        .into(),
                );
            }

            let result = fn_ctx.builder.build_call(fn_val, &llvm_args, "calltmp")?;
            let ret_ty = *return_type;
            let result_val = call_result_to_value(fn_ctx, &result);
            emit_drop_borrowed_fresh_args(fn_ctx, &arguments, &arg_values, &params)?;
            fn_ctx.emit_pending_exception_check()?;

            return Ok(TypedValue::new(result_val, ret_ty));
        }

        if let Some(fn_val) = fn_ctx.module.get_function(name_str) {
            let param_tys = fn_val.get_type().get_param_types();
            let declared_param_tys = function_declared_param_types(name_str);

            let prepared = prepare_call_args(fn_ctx, &arguments, &arg_values, &declared_param_tys)?;
            let mut llvm_args: Vec<BasicMetadataValueEnum<'ctx>> = Vec::new();
            for (arg_val, param_ty) in prepared.iter().zip(param_tys.iter()) {
                llvm_args.push(coerce_value_to_llvm(fn_ctx, arg_val.clone(), param_ty)?);
            }

            let result = fn_ctx.builder.build_call(fn_val, &llvm_args, "calltmp")?;
            let result_val = call_result_to_value(fn_ctx, &result);
            emit_drop_borrowed_fresh_args(fn_ctx, &arguments, &arg_values, &declared_param_tys)?;

            let ret_ty = function_declared_ret_ty(name_str).unwrap_or_else(|| {
                fn_val
                    .get_type()
                    .get_return_type()
                    .map(llvm_ret_ty_to_ty)
                    .unwrap_or(Ty::Void)
            });
            let result_val = if is_ffi_function(name_str) {
                normalize_ffi_result(fn_ctx, result_val, &ret_ty)?
            } else {
                result_val
            };
            fn_ctx.emit_pending_exception_check_after(name_str)?;

            return Ok(TypedValue::new(result_val, ret_ty));
        }

        let var_info = fn_ctx.lookup_var(name_str).map(|(p, t)| (p, t.clone()));
        if let Some((slot, fn_ty)) = var_info
            && matches!(fn_ty, Ty::Function { .. })
        {
            let loaded = fn_ctx.builder.build_load(
                ty_to_llvm(&fn_ty, fn_ctx.context),
                slot,
                "fnptr_load",
            )?;
            let fn_params = if let Ty::Function { params, .. } = &fn_ty {
                params.clone()
            } else {
                Vec::new()
            };

            let prepared = prepare_call_args(fn_ctx, &arguments, &arg_values, &fn_params)?;
            let fn_val =
                emit_function_pointer_call(fn_ctx, loaded.into_pointer_value(), &prepared, &fn_ty)?;
            emit_drop_borrowed_fresh_args(fn_ctx, &arguments, &arg_values, &fn_params)?;
            fn_ctx.emit_pending_exception_check()?;
            return Ok(fn_val);
        }

        let builtins = [
            "ntsc_print_i64",
            "ntsc_print_f64",
            "ntsc_bool_to_string",
            "ntsc_i64_to_string",
            "ntsc_f64_to_string",
        ];

        if builtins.contains(&name_str)
            && let Some(fn_val) = fn_ctx.module.get_function(name_str)
        {
            let mut llvm_args: Vec<BasicMetadataValueEnum<'ctx>> = Vec::new();
            for arg_val in &arg_values {
                llvm_args.push(arg_val.value.into());
            }
            let result = fn_ctx.builder.build_call(fn_val, &llvm_args, "calltmp")?;
            let ret_val = call_result_to_value(fn_ctx, &result);
            return Ok(TypedValue::new(ret_val, Ty::Any));
        }

        if let Some(struct_ty) = fn_ctx.module.get_struct_type(name_str) {
            let result =
                emit_class_constructor(fn_ctx, struct_ty, name_str, &arguments, &arg_values, None)?;

            fn_ctx.emit_pending_exception_check()?;
            return Ok(result);
        }

        return Err(crate::CodegenError::LLVMError(format!(
            "undefined function `{name_str}`"
        )));
    }

    if let Expr::Member { object, property } = callee {
        let prop_name = property.lexeme();

        if let Some(output) = ntsc_ast::rust::RustType::from_member(prop_name) {
            return super::rust_expression::emit(fn_ctx, callee, &arguments, output);
        }
        if let Some((crate_name, bridge_name, _path)) = rust_member_call_target(callee) {
            if super::rust_async(&crate_name, &bridge_name) {
                return Err(crate::CodegenError::LLVMError(format!(
                    "`{bridge_name}` from crate `{crate_name}` is async: call it with `await @{crate_name}.{bridge_name}(...)` instead of a plain call (a plain call would return an unpolled op handle)"
                )));
            }
            let arg_values = emit_call_arguments(fn_ctx, &arguments)?;
            let bridge_name =
                select_call_bridge(&crate_name, &bridge_name, &arguments, &arg_values, false)?;
            let crate_escaped = crate_name.replace('-', "_");
            let symbol = format!("ntsc_adaptor_{crate_escaped}_{bridge_name}");
            let i64_ty = fn_ctx.context.i64_type();
            let param_tys: Vec<inkwell::types::BasicMetadataTypeEnum> =
                arg_values.iter().map(|_| i64_ty.into()).collect();
            let fn_ty = i64_ty.fn_type(&param_tys, false);
            let fn_val = fn_ctx.module.get_function(&symbol).unwrap_or_else(|| {
                fn_ctx
                    .module
                    .add_function(&symbol, fn_ty, Some(inkwell::module::Linkage::External))
            });
            let llvm_args = rust_abi_arguments(
                fn_ctx,
                &crate_name,
                &bridge_name,
                &arguments,
                &arg_values,
                false,
            )?;
            let result = llvm_args.call(fn_ctx, fn_val)?;
            let ret_val = call_result_to_value(fn_ctx, &result);
            let (ret_val, ret_ty) =
                lower_rust_call_result(fn_ctx, ret_val, &crate_name, &bridge_name);
            emit_drop_borrowed_fresh_args(fn_ctx, &arguments, &arg_values, &[])?;
            super::share_object_call_args(
                fn_ctx,
                &super::ObjectCallee::Foreign,
                &arguments,
                &arg_values,
            )?;
            fn_ctx.emit_pending_exception_check()?;
            return Ok(TypedValue::new(ret_val, ret_ty));
        }

        if let Expr::Variable { name } = object.as_ref()
            && fn_ctx.lookup_var(name.lexeme()).is_none()
        {
            let module_name = name.lexeme();
            let stripped_module = module_name.trim_start_matches('@').to_string();
            if let Some(crate_name) =
                super::RUST_CRATE_NAMESPACES.with(|m| m.borrow().get(&stripped_module).cloned())
            {
                if super::rust_async(&crate_name, prop_name) {
                    return Err(crate::CodegenError::LLVMError(format!(
                        "`{prop_name}` from crate `{crate_name}` is async: call it with `await @{stripped_module}.{prop_name}(...)` instead of a plain call (a plain call would return an unpolled op handle)"
                    )));
                }
                let crate_escaped = crate_name.replace('-', "_");
                let symbol = format!("ntsc_adaptor_{}_{}", crate_escaped, prop_name);
                let arg_values = emit_call_arguments(fn_ctx, &arguments)?;
                let i64_ty = fn_ctx.context.i64_type();
                let param_tys: Vec<inkwell::types::BasicMetadataTypeEnum> =
                    arg_values.iter().map(|_| i64_ty.into()).collect();
                let fn_ty = i64_ty.fn_type(&param_tys, false);
                let fn_val = fn_ctx.module.get_function(&symbol).unwrap_or_else(|| {
                    fn_ctx.module.add_function(
                        &symbol,
                        fn_ty,
                        Some(inkwell::module::Linkage::External),
                    )
                });
                let mut llvm_args: Vec<inkwell::values::BasicMetadataValueEnum> = Vec::new();
                for arg in &arg_values {
                    let val = arg.value;
                    let coerced: inkwell::values::BasicValueEnum = if val.is_int_value() {
                        let iv = val.into_int_value();
                        if iv.get_type().get_bit_width() == 1 {
                            fn_ctx
                                .builder
                                .build_int_z_extend(iv, i64_ty, "bool_to_i64")
                                .unwrap()
                                .into()
                        } else if iv.get_type().get_bit_width() != 64 {
                            fn_ctx
                                .builder
                                .build_int_s_extend_or_bit_cast(iv, i64_ty, "ext")
                                .unwrap()
                                .into()
                        } else {
                            iv.into()
                        }
                    } else if val.is_float_value() {
                        let fv = val.into_float_value();
                        fn_ctx
                            .builder
                            .build_bit_cast(fv, i64_ty, "f64_to_i64")
                            .unwrap()
                    } else if val.is_pointer_value() {
                        fn_ctx
                            .builder
                            .build_ptr_to_int(val.into_pointer_value(), i64_ty, "ptr_to_i64")
                            .unwrap()
                            .into()
                    } else {
                        // For string handles (i64) or other, fallback to i64 zero.
                        i64_ty.const_zero().into()
                    };
                    llvm_args.push(coerced.into());
                }
                let result = fn_ctx.builder.build_call(fn_val, &llvm_args, "rust_call")?;
                let ret_val = call_result_to_value(fn_ctx, &result);
                let (ret_val, ret_ty) =
                    lower_rust_call_result(fn_ctx, ret_val, &crate_name, prop_name);
                emit_drop_borrowed_fresh_args(fn_ctx, &arguments, &arg_values, &[])?;
                super::share_object_call_args(
                    fn_ctx,
                    &super::ObjectCallee::Foreign,
                    &arguments,
                    &arg_values,
                )?;
                fn_ctx.emit_pending_exception_check()?;
                return Ok(TypedValue::new(ret_val, ret_ty));
            }
            if module_name.starts_with('@')
                && super::RUST_CRATE_NAMESPACES
                    .with(|m| m.borrow().get(&stripped_module).cloned())
                    .is_none()
            {
                return Err(crate::CodegenError::LLVMError(format!(
                    "unknown Rust crate `{module_name}`: add it under `[rust-deps]` in neutron.toml and run `ntsc cargo install {stripped_module}`"
                )));
            }

            // `chan.new(capacity)` — create a virtual-task channel. The
            // element-ownership flag comes from the annotated slot type the
            // initializer is stored into (`chan[string]` owns its heap
            // elements, `chan[int]` stores raw scalars).
            if module_name == "chan" && prop_name == "new" {
                if arguments.len() != 1 {
                    return Err(crate::CodegenError::LLVMError(
                        "chan.new expects exactly 1 capacity argument".into(),
                    ));
                }
                let arg_values = emit_call_arguments(fn_ctx, &arguments)?;
                let capacity = arg_values
                    .first()
                    .ok_or_else(|| {
                        crate::CodegenError::LLVMError("chan.new expects a capacity".into())
                    })?
                    .value
                    .into_int_value();
                let element = match &fn_ctx.expected_ty {
                    Some(Ty::Chan(element)) => (**element).clone(),
                    _ => Ty::Any,
                };
                let owns_elements = if ty_is_owned_handle(&element) { 1 } else { 0 };
                let new_fn = fn_ctx
                    .module
                    .get_function("ntask_chan_new")
                    .ok_or_else(|| {
                        crate::CodegenError::LLVMError("ntask_chan_new not declared".into())
                    })?;
                let result = fn_ctx.builder.build_call(
                    new_fn,
                    &[
                        capacity.into(),
                        fn_ctx
                            .context
                            .i8_type()
                            .const_int(owns_elements, false)
                            .into(),
                    ],
                    "chan_new",
                )?;
                let handle = call_result_to_value(fn_ctx, &result);
                return Ok(TypedValue::new(handle, Ty::Chan(Box::new(element))));
            }

            // A stdlib alias (`use strings as s`) dispatches against the real
            // module name: native functions are `ntsc_strings_*` and the
            // routed opcodes key off the module name.
            let dispatch_module = super::STDLIB_ALIASES
                .with(|m| m.borrow().get(module_name).cloned())
                .unwrap_or_else(|| module_name.to_string());

            if dispatch_module == "arrays" {
                if let Some(result) =
                    super::scalar_array::emit_metadata_query(fn_ctx, callee, &arguments)?
                {
                    fn_ctx.emit_pending_exception_check()?;
                    return Ok(result);
                }
                let mut arg_values = emit_call_arguments(fn_ctx, &arguments)?;

                if let Some(first) = arg_values.first().cloned()
                    && matches!(first.ntsc_type, Ty::Shared(_))
                {
                    arg_values[0] = deref_shared(fn_ctx, first)?;
                }
                if prop_name == "push"
                    && arg_values.len() == 2
                    && has_class_reference(&array_elem_ty(&arg_values[0].ntsc_type))
                {
                    acquire_class_value(fn_ctx, &arguments[1], &arg_values[1])?;
                }
                let result = emit_rc_array_op(fn_ctx, prop_name, &arg_values)?;

                let param_types = array_op_param_types(prop_name, &arg_values);
                emit_drop_borrowed_fresh_args(fn_ctx, &arguments, &arg_values, &param_types)?;
                fn_ctx.emit_pending_exception_check()?;
                return Ok(result);
            }

            if matches!(dispatch_module.as_str(), "sort" | "testing")
                || (dispatch_module == "random" && matches!(prop_name, "shuffle" | "weighted"))
                || (dispatch_module == "process" && prop_name == "spawn_thread")
            {
                let mut arg_values = emit_call_arguments(fn_ctx, &arguments)?;
                if let Some(first) = arg_values.first().cloned()
                    && matches!(first.ntsc_type, Ty::Shared(_))
                {
                    arg_values[0] = deref_shared(fn_ctx, first)?;
                }
                let result =
                    emit_routed_module_op(fn_ctx, &dispatch_module, prop_name, &arg_values)?;
                emit_drop_borrowed_fresh_args(fn_ctx, &arguments, &arg_values, &[])?;
                fn_ctx.emit_pending_exception_check()?;
                return Ok(result);
            }

            // A file-import namespace (`use "file.nt" as arm` -> `arm.func()`)
            // dispatches to the module's own function, whose global name is
            // the namespaced `arm::func`. A namespaced class is constructed
            // through the alias as well (`arm.Counter(...)`).
            let namespaced_fn = format!("{module_name}::{prop_name}");
            if let Some(fn_val) = fn_ctx.module.get_function(&namespaced_fn) {
                let arg_values = emit_call_arguments(fn_ctx, &arguments)?;
                let param_tys = fn_val.get_type().get_param_types();
                let declared_param_tys = function_declared_param_types(&namespaced_fn);
                let prepared =
                    prepare_call_args(fn_ctx, &arguments, &arg_values, &declared_param_tys)?;
                let mut llvm_args: Vec<BasicMetadataValueEnum<'ctx>> = Vec::new();
                for (arg_val, param_ty) in prepared.iter().zip(param_tys.iter()) {
                    llvm_args.push(coerce_value_to_llvm(fn_ctx, arg_val.clone(), param_ty)?);
                }
                let result = fn_ctx
                    .builder
                    .build_call(fn_val, &llvm_args, "alias_call")?;
                let result_val = call_result_to_value(fn_ctx, &result);
                emit_drop_borrowed_fresh_args(
                    fn_ctx,
                    &arguments,
                    &arg_values,
                    &declared_param_tys,
                )?;
                let ret_ty = function_declared_ret_ty(&namespaced_fn).unwrap_or_else(|| {
                    fn_val
                        .get_type()
                        .get_return_type()
                        .map(llvm_ret_ty_to_ty)
                        .unwrap_or(Ty::Void)
                });
                fn_ctx.emit_pending_exception_check()?;
                return Ok(TypedValue::new(result_val, ret_ty));
            }
            if let Some(struct_ty) = fn_ctx.module.get_struct_type(&namespaced_fn) {
                let arg_values = emit_call_arguments(fn_ctx, &arguments)?;
                let result = emit_class_constructor(
                    fn_ctx,
                    struct_ty,
                    &namespaced_fn,
                    &arguments,
                    &arg_values,
                    None,
                )?;
                fn_ctx.emit_pending_exception_check()?;
                return Ok(result);
            }

            // A stdlib alias (`use strings as s`) was already resolved to the
            // real module name above; emit the native ABI call against it.
            let abi_fn_name = format!("ntsc_{dispatch_module}_{prop_name}");
            if let Some(fn_val) = fn_ctx.module.get_function(&abi_fn_name) {
                let arg_values = emit_call_arguments(fn_ctx, &arguments)?;

                let param_tys = fn_val.get_type().get_param_types();
                if arg_values.len() != param_tys.len() {
                    // The stdlib ABI is a fixed C signature, and the caller
                    // below zips provided values against declared params,
                    // which would either truncate extra arguments or feed
                    // the verifier a short call.
                    return Err(crate::CodegenError::LLVMError(format!(
                        "`{module_name}.{prop_name}` expects {} argument{}, got {}",
                        param_tys.len(),
                        if param_tys.len() == 1 { "" } else { "s" },
                        arg_values.len()
                    )));
                }
                let mut llvm_args: Vec<BasicMetadataValueEnum<'ctx>> = Vec::new();
                for (arg_val, param_ty) in arg_values.iter().zip(param_tys.iter()) {
                    let borrowed = deref_shared(fn_ctx, arg_val.clone())?;
                    llvm_args.push(coerce_value_to_llvm(fn_ctx, borrowed, param_ty)?);
                }
                let result = fn_ctx.builder.build_call(fn_val, &llvm_args, "modcall")?;
                let mut ret_val = call_result_to_value(fn_ctx, &result);

                emit_drop_borrowed_fresh_args(fn_ctx, &arguments, &arg_values, &[])?;
                let ty = stdlib_return_ty(&abi_fn_name);

                if ty == Ty::Bool
                    && ret_val.is_int_value()
                    && ret_val.into_int_value().get_type().get_bit_width() == 8
                {
                    ret_val = fn_ctx
                        .builder
                        .build_int_truncate(
                            ret_val.into_int_value(),
                            fn_ctx.context.bool_type(),
                            "std_bool",
                        )?
                        .into();
                }
                fn_ctx.emit_pending_exception_check()?;
                return normalize_self(fn_ctx, TypedValue::new(ret_val, ty));
            }
        }

        let obj_val = emit_expression(fn_ctx, object)?;

        let obj_val = deref_shared(fn_ctx, obj_val)?;

        let arg_values = emit_call_arguments(fn_ctx, &arguments)?;

        // A Rust object handle held in a tracked variable dispatches its
        // method syntax to the crate's adaptor bridge (`re.is_match(s)`
        // becomes `ntsc_adaptor_regex_Regex_is_match_2(re, s)`).
        if let Expr::Variable { name } = object.as_ref()
            && let Some((crate_name, type_path)) = super::rust_object_var(name.lexeme())
            && let Some((bridge_name, _ret_label)) =
                super::rust_method(&crate_name, &type_path, prop_name)
        {
            if type_path == "#RustSession"
                && !matches!(
                    (prop_name, arg_values.as_slice()),
                    ("done", [])
                        | (
                            "resume",
                            [TypedValue {
                                ntsc_type: Ty::Int,
                                ..
                            }]
                        )
                )
            {
                return Err(crate::CodegenError::LLVMError(format!(
                    "Rust session expects done() or resume(int), got {prop_name}"
                )));
            }
            let bridge_name =
                select_call_bridge(&crate_name, &bridge_name, &arguments, &arg_values, true)?;
            let crate_escaped = crate_name.replace('-', "_");
            let symbol = if type_path == "#RustSession" {
                format!("__ntsc_session_{crate_escaped}_{prop_name}")
            } else {
                format!("ntsc_adaptor_{crate_escaped}_{bridge_name}")
            };
            let i64_ty = fn_ctx.context.i64_type();
            let mut param_tys: Vec<inkwell::types::BasicMetadataTypeEnum> =
                arg_values.iter().map(|_| i64_ty.into()).collect();
            param_tys.insert(0, i64_ty.into());
            let fn_ty = i64_ty.fn_type(&param_tys, false);
            let fn_val = fn_ctx.module.get_function(&symbol).unwrap_or_else(|| {
                fn_ctx
                    .module
                    .add_function(&symbol, fn_ty, Some(inkwell::module::Linkage::External))
            });
            let mut llvm_args = rust_abi_arguments(
                fn_ctx,
                &crate_name,
                &bridge_name,
                &arguments,
                &arg_values,
                true,
            )?;
            let receiver = coerce_to_i64(fn_ctx, obj_val.value)?;
            llvm_args.abi.insert(0, receiver.into());
            let result = llvm_args.call(fn_ctx, fn_val)?;
            let ret_val = call_result_to_value(fn_ctx, &result);
            let (ret_val, ret_ty) =
                lower_rust_call_result(fn_ctx, ret_val, &crate_name, &bridge_name);
            emit_drop_borrowed_fresh_args(fn_ctx, &arguments, &arg_values, &[])?;
            fn_ctx.emit_pending_exception_check()?;
            return Ok(TypedValue::new(ret_val, ret_ty));
        }

        // Result/option combinators (`r.map(f)`, `opt.ok_or(e)`, ...) are
        // builtins on those types; a class method with the same name wins
        // for class receivers because typeck only routes here otherwise.
        if let Some(result) = super::result_cell::emit_result_combinator(
            fn_ctx,
            object,
            &obj_val,
            prop_name,
            &arguments,
            &arg_values,
        )? {
            return Ok(result);
        }

        let dispatch_label = match &obj_val.ntsc_type {
            Ty::View(inner, _) => inner.label(),
            other => other.label(),
        };

        // A `dyn` receiver dispatches through its own vtable instead of a
        // statically known class method; `own dyn` boxes the same fat
        // pointer, so unbox first.
        let dyn_target = match &obj_val.ntsc_type {
            Ty::Dyn(_) => Some(obj_val.clone()),
            Ty::Own(inner) if matches!(**inner, Ty::Dyn(_)) => {
                let loaded = super::helper::load_own_cell(fn_ctx, &obj_val, inner)?;
                Some(TypedValue::new(loaded, (**inner).clone()))
            }
            _ => None,
        };
        if let Some(receiver) = dyn_target {
            return super::dyn_obj::emit_dyn_method_call(
                fn_ctx,
                receiver,
                property,
                &arguments,
                &arg_values,
            );
        }

        let Some(declaring) = class_method_declaring_class(&dispatch_label, prop_name) else {
            return Err(crate::CodegenError::LLVMError(format!(
                "undefined method `{}` on type `{}`",
                prop_name, obj_val.ntsc_type
            )));
        };
        let method_name = format!("{declaring}.{prop_name}");

        if let Some(fn_val) = fn_ctx.module.get_function(&method_name) {
            let method_param_tys = class_method_declared_param_types(&declaring, prop_name);

            let prepared = prepare_call_args(fn_ctx, &arguments, &arg_values, &method_param_tys)?;
            let receiver = if declaring == dispatch_label {
                obj_val.value.into_pointer_value()
            } else {
                fn_ctx.builder.build_pointer_cast(
                    obj_val.value.into_pointer_value(),
                    fn_ctx.context.ptr_type(AddressSpace::default()),
                    "method_receiver",
                )?
            };
            let mut llvm_args = vec![BasicMetadataValueEnum::PointerValue(receiver)];
            for arg_val in &prepared {
                llvm_args.push(arg_val.value.into());
            }

            let result = fn_ctx.builder.build_call(fn_val, &llvm_args, "methodtmp")?;
            let ret_val = call_result_to_value(fn_ctx, &result);
            emit_drop_borrowed_fresh_args(fn_ctx, &arguments, &arg_values, &method_param_tys)?;

            if expr_is_fresh(fn_ctx, object, &obj_val) && has_class_reference(&obj_val.ntsc_type) {
                emit_drop_value(fn_ctx, &obj_val)?;
            }
            let ret_ty = class_method_ret_ty(&declaring, prop_name)
                .filter(|ty| *ty != Ty::Void)
                .or_else(|| fn_val.get_type().get_return_type().map(llvm_ret_ty_to_ty))
                .unwrap_or(Ty::Void);
            fn_ctx.emit_pending_exception_check()?;

            return Ok(TypedValue::new(ret_val, ret_ty));
        }

        return Err(crate::CodegenError::LLVMError(format!(
            "undefined method `{}` on type `{}`",
            prop_name, obj_val.ntsc_type
        )));
    }

    let callee_val = emit_expression(fn_ctx, callee)?;
    if matches!(callee_val.ntsc_type, Ty::Function { .. }) && callee_val.value.is_pointer_value() {
        let fn_ptr = callee_val.value.into_pointer_value();
        let arg_values = emit_call_arguments(fn_ctx, &arguments)?;
        let fn_params = if let Ty::Function { params, .. } = &callee_val.ntsc_type {
            params.clone()
        } else {
            Vec::new()
        };

        let prepared = prepare_call_args(fn_ctx, &arguments, &arg_values, &fn_params)?;
        let result = emit_function_pointer_call(fn_ctx, fn_ptr, &prepared, &callee_val.ntsc_type)?;
        emit_drop_borrowed_fresh_args(fn_ctx, &arguments, &arg_values, &fn_params)?;
        fn_ctx.emit_pending_exception_check()?;
        return Ok(result);
    }

    Err(crate::CodegenError::LLVMError(format!(
        "call through expression not supported for value of type `{}`",
        callee_val.ntsc_type
    )))
}

pub(crate) fn emit_function_pointer_call<'ctx>(
    fn_ctx: &mut FunctionContext<'ctx, '_>,
    fn_ptr: PointerValue<'ctx>,
    arg_values: &[TypedValue<'ctx>],
    fn_ty: &Ty,
) -> Result<TypedValue<'ctx>, crate::CodegenError> {
    let Ty::Function {
        params,
        return_type,
    } = fn_ty
    else {
        return Err(crate::CodegenError::LLVMError(format!(
            "cannot call a value of type `{fn_ty}`"
        )));
    };

    let param_tys: Vec<inkwell::types::BasicMetadataTypeEnum<'ctx>> = params
        .iter()
        .map(|p| ty_to_llvm(p, fn_ctx.context).into())
        .collect();
    let llvm_fn_ty = if **return_type == Ty::Void {
        fn_ctx.context.void_type().fn_type(&param_tys, false)
    } else {
        ty_to_llvm(return_type, fn_ctx.context).fn_type(&param_tys, false)
    };

    let mut llvm_args: Vec<BasicMetadataValueEnum<'ctx>> = Vec::new();
    for (arg, param_ty) in arg_values.iter().zip(params.iter()) {
        llvm_args.push(coerce_value(fn_ctx, arg.clone(), param_ty)?.value.into());
    }

    let result = fn_ctx
        .builder
        .build_indirect_call(llvm_fn_ty, fn_ptr, &llvm_args, "fptr_call")?;
    let result_val = call_result_to_value(fn_ctx, &result);
    Ok(TypedValue::new(result_val, (**return_type).clone()))
}
