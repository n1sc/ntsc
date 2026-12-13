//! Generate one typed Rust function for each scoped expression in the program.
use crate::{CargoError, CargoResult};
use ntsc_ast::rust::{RustExpression, RustInput, RustType};
use std::fmt::Write;

fn rust_type(ty: RustType) -> &'static str {
    match ty {
        RustType::Int | RustType::Session => "i64",
        RustType::Float => "f64",
        RustType::Bool => "bool",
        RustType::String => "String",
        RustType::Bytes => "Vec<u8>",
        RustType::Void => "()",
    }
}

pub(crate) fn render(
    expressions: &[RustExpression],
    dependency: &str,
    program: &mut String,
) -> CargoResult<String> {
    let name = dependency.replace('-', "_");
    let mut out = String::new();
    let mut session = false;
    for (index, expr) in expressions
        .iter()
        .enumerate()
        .filter(|(_, e)| e.dependency.replace('-', "_") == name)
    {
        let symbol = expr.symbol(index);
        // Check the entire literal, including delimiters, before inserting it in a function.
        let parsed = syn::parse_str::<syn::Expr>(&expr.source).map_err(|e| {
            CargoError(format!(
                "@{name}! Rust expression {}: {e}\n{}",
                index + 1,
                expr.source
            ))
        })?;
        if expr.direct_call {
            let direct = match &parsed {
                syn::Expr::Macro(_) => true,
                syn::Expr::Call(call) => matches!(&*call.func, syn::Expr::Path(_)),
                _ => false,
            };
            if !direct {
                return Err(CargoError(format!(
                    "@{name} direct call must contain one Rust invocation"
                )));
            }
        }
        let lint = if expr.allow_unsafe { "allow" } else { "forbid" };
        let mut params = Vec::new();
        let mut converted = Vec::new();
        let mut abi = Vec::new();
        let mut setup = String::new();
        for (i, input) in expr.inputs.iter().enumerate() {
            abi.push(format!("a{i}: i64"));
            let ty = match input {
                RustInput::Object { owner, path, take } => {
                    let qualified = format!("::{owner}::{path}");
                    syn::parse_str::<syn::Path>(&qualified).map_err(|e| {
                        CargoError(format!("invalid Rust object path {qualified}: {e}"))
                    })?;
                    writeln!(setup, "let tag = format!(\"{{}}{{}}\", super::ntsc_bridge_{owner}::__NTSC_TYPE_PREFIX, {path:?});").unwrap();
                    if *take {
                        params.push(format!("arg{i}: {qualified}"));
                        writeln!(setup, "let arg{i}: {qualified} = match unsafe {{ _ntsc_shared_take(a{i}, &tag) }} {{ Some(v) => v, None => return unsafe {{ _ntsc_shared_mismatch(a{i}, &tag, {qualified:?}) }} }};").unwrap();
                    } else {
                        params.push(format!("arg{i}: &{qualified}"));
                        writeln!(setup, "let arg{i}: &{qualified} = match unsafe {{ _ntsc_shared_borrow_or_arc(a{i}, &tag, &format!(\"{{tag}}#Arc\")) }} {{ Some(ptr) => unsafe {{ &*ptr }}, None => return unsafe {{ _ntsc_shared_mismatch(a{i}, &tag, {qualified:?}) }} }}; let _guard{i} = _NtscObjectBorrow::Shared(a{i});").unwrap();
                    }
                    converted.push(format!("arg{i}"));
                    continue;
                }
                RustInput::Value(ty) => ty,
            };
            params.push(format!("arg{i}: {}", rust_type(*ty)));
            converted.push(match ty {
                RustType::String => format!("unsafe {{ _ntsc_handle_to_string(a{i}) }}"),
                RustType::Bytes => format!("(0..unsafe {{ ntsc_array_len(a{i}) }}).map(|j| u8::try_from(unsafe {{ ntsc_array_get(a{i}, j) }}).expect(\"Rust bytes input outside 0..=255\")).collect::<Vec<_>>()"),
                RustType::Bool => format!("a{i} != 0"),
                RustType::Float => format!("f64::from_bits(a{i} as u64)"),
                RustType::Int => format!("a{i}"),
                _ => return Err(CargoError("invalid Rust expression input".into())),
            });
        }
        let is_session = expr.output == RustType::Session;
        if is_session {
            session = true;
            params.push(format!("session: crate::bridges::Exchange_{name}"));
            converted.push("exchange".into());
        }
        let asynchronous = if is_session { "async " } else { "" };
        let safety = if expr.allow_unsafe { "unsafe " } else { "" };
        let module = format!("__ntsc_expression_{index}");
        // The parser checked the complete expression above. Preserve its source
        // lines for rustc diagnostics and terminate any trailing line comment.
        let mut body = format!("\n{}\n", expr.source);
        if expr.direct_call {
            if expr.allow_unsafe {
                body = format!("unsafe {{ {body} }}");
            }
            body = match expr.output {
                RustType::Int => format!(
                    "i64::try_from({body}).expect(\"Rust result exceeds Neutron int range\")"
                ),
                RustType::Float => format!("f64::from({body})"),
                RustType::String => format!("String::from({body})"),
                RustType::Bytes => format!("Vec::<u8>::from({body})"),
                RustType::Void => format!("{{ let _ = {body}; }}"),
                _ => body,
            };
        }
        writeln!(program, "#[{lint}(unsafe_code)] #[deny(unsafe_op_in_unsafe_fn)] pub(crate) mod {module} {{ use ::{name} as dep; pub(crate) {asynchronous}{safety}fn eval({}) -> {} {{ {body} }} }}", params.join(", "), rust_type(expr.output)).unwrap();
        let mut call = format!("crate::program::{module}::eval({})", converted.join(", "));
        if expr.allow_unsafe {
            call = format!("unsafe {{ {call} }}");
        }
        let result = match expr.output {
            RustType::Int => call,
            RustType::Bool => format!("i64::from({call})"),
            RustType::Float => format!("{call}.to_bits() as i64"),
            RustType::String => format!("unsafe {{ _ntsc_str_to_handle(&{call}) }}"),
            RustType::Bytes => format!(
                "{{ let bytes = {call}; let array = unsafe {{ ntsc_array_new_typed(8, bytes.len() as i64, 0) }}; for byte in bytes {{ unsafe {{ ntsc_array_push(array, i64::from(byte)) }}; }} array }}"
            ),
            RustType::Void => format!("{{ {call}; 0 }}"),
            RustType::Session => format!(
                "{{ let exchange = __NtscExchange::default(); let state = __NtscSession {{ exchange: exchange.clone(), future: Some(Box::pin({call})) }}; unsafe {{ _ntsc_shared_put(state, __NTSC_SESSION_TAG) }} }}"
            ),
        };
        writeln!(
            out,
            "#[allow(unsafe_code)] #[unsafe(no_mangle)] pub unsafe extern \"C\" fn {symbol}({}) -> i64 {{
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {{ {setup} {result} }})) {{
                Ok(v) => v, Err(p) => unsafe {{ _ntsc_panic_to_handle(p) }}
            }}
        }}",
            abi.join(", ")
        )
        .unwrap();
    }
    if session {
        out.push_str(&include_str!("rust_session.in.rs").replace("__DEPENDENCY__", &name));
    }
    Ok(out)
}
