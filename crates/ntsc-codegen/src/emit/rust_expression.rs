use super::*;
use ntsc_ast::rust::{RustExpression, RustInput, RustType};

thread_local! {
    static EXPRESSIONS: RefCell<HashMap<RustExpression, usize>> = RefCell::new(HashMap::new());
}

/// Requests for the program most recently compiled on this thread.
pub fn take_rust_expressions() -> Vec<RustExpression> {
    let mut indexed: Vec<_> = EXPRESSIONS.take().into_iter().collect();
    indexed.sort_unstable_by_key(|(_, index)| *index);
    indexed.into_iter().map(|(request, _)| request).collect()
}

pub(super) fn emit<'ctx>(
    fn_ctx: &mut FunctionContext<'ctx, '_>,
    callee: &Expr,
    arguments: &[Expr],
    output: RustType,
) -> Result<TypedValue<'ctx>, crate::CodegenError> {
    let error = |message| crate::CodegenError::LLVMError(format!("{}: {message}", callee.span()));
    let (dependency, _, marker) = rust_member_call_target(callee)
        .ok_or_else(|| error("import the Rust dependency with `use @crate` first".to_string()))?;
    let Some((
        Expr::Literal {
            value: LiteralValue::String(source),
            ..
        },
        args,
    )) = arguments.split_first()
    else {
        return Err(error("expected literal Rust expression".to_string()));
    };
    let mut values = emit_call_arguments(fn_ctx, args)?;
    let mut inputs = Vec::with_capacity(args.len());
    let mut consumed = Vec::new();
    for (i, (expr, value)) in args.iter().zip(&values).enumerate() {
        let take = marker.split('/').skip(1).any(|flag| {
            flag.strip_prefix("take")
                .and_then(|n| n.parse::<usize>().ok())
                == Some(i)
        });
        let mut origin = expr;
        while let Expr::Grouping { expression, .. } = origin {
            origin = expression;
        }
        let object = fresh_object_call(origin).or_else(|| match origin {
            Expr::Variable { name } => rust_object_var(name.lexeme()),
            _ => None,
        });
        if let Some((owner, path)) = object {
            if path == "#RustSession" {
                return Err(error(
                    "use resume() or done() to drive a Rust session".into(),
                ));
            }
            if output == RustType::Session && !take {
                return Err(error(
                    "a session needs ownership of this Rust object; use `take: object`".into(),
                ));
            }
            if take && let Expr::Variable { name } = origin {
                if consumed.iter().any(|(_, other, _)| other == name.lexeme()) {
                    return Err(error(format!(
                        "Rust object `{}` is taken twice",
                        name.lexeme()
                    )));
                }
                consumed.push((i, name.lexeme().to_owned(), owner.clone()));
            }
            inputs.push(RustInput::Object {
                owner: owner.replace('-', "_"),
                path,
                take,
            });
            continue;
        }
        if take {
            return Err(error("take requires an owned Rust object".into()));
        }
        let ty = match &value.ntsc_type {
            Ty::Int => RustType::Int,
            Ty::Bool => RustType::Bool,
            Ty::Float => RustType::Float,
            Ty::String => RustType::String,
            Ty::Array(elem) if **elem == Ty::Int => RustType::Bytes,
            ty => {
                return Err(error(format!(
                    "unsupported Rust expression input type `{ty}`"
                )));
            }
        };
        inputs.push(RustInput::Value(ty));
    }
    let request = RustExpression {
        dependency,
        source: source.clone(),
        inputs,
        output,
        allow_unsafe: fn_ctx.unsafe_depth > 0,
        direct_call: marker.ends_with("/call"),
    };
    let symbol = EXPRESSIONS.with(|requests| {
        let mut requests = requests.borrow_mut();
        let next = requests.len();
        let entry = match requests.entry(request) {
            std::collections::hash_map::Entry::Occupied(entry) => entry,
            std::collections::hash_map::Entry::Vacant(entry) => entry.insert_entry(next),
        };
        entry.key().symbol(*entry.get())
    });
    let i64_ty = fn_ctx.context.i64_type();
    let params = vec![i64_ty.into(); values.len()];
    let function = fn_ctx.module.get_function(&symbol).unwrap_or_else(|| {
        fn_ctx
            .module
            .add_function(&symbol, i64_ty.fn_type(&params, false), None)
    });
    // Transfer each moved slot's reference into the call. If the registry
    // refuses a take (for example, a live alias), release that reference
    // after the wrapper returns, including on the exception path.
    for (i, name, _) in &consumed {
        if let Some((slot, _)) = fn_ctx.lookup_var(name) {
            values[*i].value = fn_ctx.builder.build_load(i64_ty, slot, "taken_object")?;
            fn_ctx.builder.build_store(slot, i64_ty.const_zero())?;
        }
        if let Some(slot) = super::frame_object_slot(fn_ctx, name)? {
            fn_ctx.builder.build_store(slot, i64_ty.const_zero())?;
        }
    }
    let raw_args = values
        .iter()
        .map(|v| Ok(coerce_to_i64(fn_ctx, v.value)?.into()))
        .collect::<Result<Vec<_>, crate::CodegenError>>()?;
    let call = fn_ctx
        .builder
        .build_call(function, &raw_args, "rust_expression")?;
    for (i, _, owner) in consumed {
        emit_object_release(fn_ctx, &owner, coerce_to_i64(fn_ctx, values[i].value)?)?;
    }
    let raw = call_result_to_value(fn_ctx, &call);
    let ty = match output {
        RustType::Int => Ty::Int,
        RustType::Bool => Ty::Bool,
        RustType::Float => Ty::Float,
        RustType::String => Ty::String,
        RustType::Session => Ty::Int,
        RustType::Bytes => Ty::Array(Box::new(Ty::Int)),
        RustType::Void => Ty::Void,
    };
    let (value, ty) = lower_typed_rust_result(fn_ctx, raw, ty);
    emit_drop_borrowed_fresh_args(fn_ctx, args, &values, &[])?;
    fn_ctx.emit_pending_exception_check()?;
    Ok(TypedValue::new(value, ty))
}
