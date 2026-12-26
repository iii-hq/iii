//! `#[iii_sdk::function]`: the function stays as written, and a definition
//! that `register_worker` registers is added beside it.

use std::path::{Path, PathBuf};

use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, quote, quote_spanned};
use syn::{
    Expr, ExprLit, Ident, ItemFn, Lit, LitStr, Signature, Token, Type, ext::IdentExt,
    meta::ParseNestedMeta, parse::Parser,
};

use crate::manifest::{self, NameError};

const OPTIONS: &str = "`function_id`, `description`, `metadata`, `request_format`, \
    `response_format`, `args_format`, `args_format_value`, `private`, `observable`, \
    `local_dispatch`, `trace_payloads`, `trace_payloads_when` and `bound`";

/// The options of the attribute: the options of the registration call, and
/// `function_id`.
#[derive(Default)]
struct Options {
    function_id: Option<LitStr>,
    description: Option<Expr>,
    metadata: Option<Expr>,
    request_format: Option<Expr>,
    response_format: Option<Expr>,
    args_format: Option<Type>,
    args_format_value: Option<Expr>,
    private: Option<Expr>,
    observable: Option<Expr>,
    local_dispatch: Option<Expr>,
    trace_payloads: Option<Expr>,
    trace_payloads_when: Option<Expr>,
    bound: Option<Expr>,
}

impl Options {
    fn parse(attr: TokenStream) -> syn::Result<Self> {
        let mut options = Self::default();
        syn::meta::parser(|meta| options.set(&meta)).parse2(attr)?;
        // With the builder the last call wins; the options here have no order.
        if let (Some(_), Some(when)) = (&options.trace_payloads, &options.trace_payloads_when) {
            return Err(syn::Error::new_spanned(
                when,
                "set at most one of `trace_payloads` and `trace_payloads_when`",
            ));
        }
        Ok(options)
    }

    fn set(&mut self, meta: &ParseNestedMeta) -> syn::Result<()> {
        let name = meta
            .path
            .get_ident()
            .map(ToString::to_string)
            .unwrap_or_default();
        let expr = || -> syn::Result<Expr> { meta.value()?.parse() };
        match name.as_str() {
            "function_id" => {
                let value = expr()?;
                let Expr::Lit(ExprLit {
                    lit: Lit::Str(id), ..
                }) = value
                else {
                    return Err(syn::Error::new_spanned(
                        value,
                        "`function_id` takes a string literal",
                    ));
                };
                once(&mut self.function_id, meta, id)
            }
            "description" => once(&mut self.description, meta, expr()?),
            "metadata" => once(&mut self.metadata, meta, expr()?),
            "request_format" => once(&mut self.request_format, meta, expr()?),
            "response_format" => once(&mut self.response_format, meta, expr()?),
            "args_format" => {
                let schema_type = meta.value()?.parse()?;
                once(&mut self.args_format, meta, schema_type)
            }
            "args_format_value" => once(&mut self.args_format_value, meta, expr()?),
            "private" => {
                // `private` alone is `private = true`.
                let value = if meta.input.peek(Token![=]) {
                    expr()?
                } else {
                    syn::parse_quote!(true)
                };
                once(&mut self.private, meta, value)
            }
            "observable" => once(&mut self.observable, meta, expr()?),
            "local_dispatch" => once(&mut self.local_dispatch, meta, expr()?),
            "trace_payloads" => once(&mut self.trace_payloads, meta, expr()?),
            "trace_payloads_when" => once(&mut self.trace_payloads_when, meta, expr()?),
            "bound" => once(&mut self.bound, meta, expr()?),
            _ => Err(meta.error(format!(
                "`{}` is not an option of `#[iii_sdk::function]`; the options are {OPTIONS}",
                meta.path.to_token_stream()
            ))),
        }
    }
}

fn once<T>(slot: &mut Option<T>, meta: &ParseNestedMeta, value: T) -> syn::Result<()> {
    if slot.is_some() {
        return Err(meta.error(format!("`{}` is set twice", meta.path.to_token_stream())));
    }
    *slot = Some(value);
    Ok(())
}

/// The handler forms of the registration call: one argument, the request,
/// and the metadata as an optional second one.
fn check_signature(sig: &Signature) -> syn::Result<()> {
    if let Some(receiver) = sig.receiver() {
        return Err(syn::Error::new_spanned(
            receiver,
            "`#[iii_sdk::function]` goes on a module-level `fn`, not on a method",
        ));
    }
    if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &sig.generics,
            "a function of `#[iii_sdk::function]` takes no generic parameters",
        ));
    }
    if let Some(unsafety) = &sig.unsafety {
        return Err(syn::Error::new_spanned(
            unsafety,
            "a function of `#[iii_sdk::function]` cannot be `unsafe`",
        ));
    }
    if let Some(abi) = &sig.abi {
        return Err(syn::Error::new_spanned(
            abi,
            "a function of `#[iii_sdk::function]` cannot have an `extern` ABI",
        ));
    }
    if !(1..=2).contains(&sig.inputs.len()) {
        return Err(syn::Error::new(
            sig.paren_token.span.join(),
            "a function of `#[iii_sdk::function]` takes the request, and the metadata \
             (`Option<Value>`) as an optional second argument",
        ));
    }
    Ok(())
}

/// The function's id, and the manifest that gave the worker's name.
fn function_id(
    options: &Options,
    name: &Ident,
    start: Option<&Path>,
) -> syn::Result<(String, Option<PathBuf>)> {
    // An id set by hand is taken as the registration call takes it.
    if let Some(literal) = &options.function_id {
        let id = literal.value();
        if id.trim().is_empty() {
            return Err(syn::Error::new(literal.span(), "`function_id` is empty"));
        }
        return Ok((id, None));
    }

    let handler = name.unraw().to_string();
    let required = |reason: String| {
        syn::Error::new(
            Span::call_site(),
            format!(
                "`function_id` is required: {reason}. Set the id: \
                 `#[iii_sdk::function(function_id = \"<worker>::{handler}\")]`"
            ),
        )
    };
    let (worker, path) = match start.map(manifest::worker_name) {
        None | Some(Err(NameError::NoManifest)) => {
            return Err(required(format!(
                "no `{}` at or above the crate gives the worker name of the id `<worker>::{handler}`",
                manifest::WORKER_FILE
            )));
        }
        Some(Err(NameError::Unreadable { path, reason })) => {
            return Err(required(format!(
                "`{}` cannot be read ({reason})",
                path.display()
            )));
        }
        Some(Err(NameError::NoName { path })) => {
            return Err(required(format!(
                "`{}` has no top-level `name`",
                path.display()
            )));
        }
        Some(Err(NameError::Invalid { path, name })) => {
            return Err(required(format!(
                "the worker name `{name}` in `{}` is not a part of a function id \
                 (ASCII letters, digits, `_` and `-`)",
                path.display()
            )));
        }
        Some(Ok(found)) => found,
    };
    if !manifest::is_id_part(&handler) {
        return Err(required(format!(
            "the function name `{handler}` is not a part of a function id \
             (ASCII letters, digits, `_` and `-`)"
        )));
    }
    let id = format!("{worker}::{handler}");
    // The inferred id matches the function-id pattern of the spec.
    debug_assert!(manifest::is_function_id(&id));
    Ok((id, Some(path)))
}

/// The function as written, and its definition. On an error, the function
/// stays as written beside the error, so that its callers still compile.
pub(crate) fn expand(attr: TokenStream, item: TokenStream, start: Option<&Path>) -> TokenStream {
    let function: ItemFn = match syn::parse2(item.clone()) {
        Ok(function) => function,
        Err(_) => {
            let error = syn::Error::new(
                Span::call_site(),
                "`#[iii_sdk::function]` goes on a module-level `fn`",
            )
            .into_compile_error();
            return quote!(#item #error);
        }
    };
    let definition = definition(attr, &function, start).unwrap_or_else(|e| e.into_compile_error());
    quote!(#function #definition)
}

fn definition(
    attr: TokenStream,
    function: &ItemFn,
    start: Option<&Path>,
) -> syn::Result<TokenStream> {
    let options = Options::parse(attr)?;
    let sig = &function.sig;
    check_signature(sig)?;
    let (id, manifest) = function_id(&options, &sig.ident, start)?;

    let name = &sig.ident;
    let constructor = if sig.asyncness.is_some() {
        quote!(new_async)
    } else {
        quote!(new)
    };
    // A handler type that the registration does not take is reported at the
    // function's name.
    let mut registration =
        quote_spanned!(name.span()=> ::iii_sdk::RegisterFunction::#constructor(#name));
    let mut call = |method: TokenStream, value: Option<&dyn ToTokens>| {
        if let Some(value) = value {
            registration = quote!(#registration.#method(#value));
        }
    };
    call(
        quote!(description),
        options.description.as_ref().map(|e| e as _),
    );
    call(quote!(metadata), options.metadata.as_ref().map(|e| e as _));
    call(
        quote!(request_format),
        options.request_format.as_ref().map(|e| e as _),
    );
    call(
        quote!(response_format),
        options.response_format.as_ref().map(|e| e as _),
    );
    call(
        quote!(args_format_value),
        options.args_format_value.as_ref().map(|e| e as _),
    );
    call(
        quote!(observable),
        options.observable.as_ref().map(|e| e as _),
    );
    call(
        quote!(local_dispatch),
        options.local_dispatch.as_ref().map(|e| e as _),
    );
    call(
        quote!(trace_payloads),
        options.trace_payloads.as_ref().map(|e| e as _),
    );
    call(
        quote!(trace_payloads_when),
        options.trace_payloads_when.as_ref().map(|e| e as _),
    );
    call(quote!(bound), options.bound.as_ref().map(|e| e as _));
    if let Some(args) = &options.args_format {
        registration = quote!(#registration.args_format::<#args>());
    }
    if let Some(private) = &options.private {
        registration = quote!(::iii_sdk::__private::private(#registration, #private));
    }

    // Cargo builds the crate again when the manifest changes: rustc tracks
    // each file that `include_bytes!` reads. A nearer manifest added later is
    // not tracked: stable Rust cannot track a missing file (the docs say so).
    let tracked = manifest.as_deref().and_then(Path::to_str).map(|path| {
        let path = LitStr::new(path, Span::call_site());
        quote!(
            const _: &[u8] = ::core::include_bytes!(#path);
        )
    });

    Ok(quote! {
        const _: () = {
            #tracked
            fn __iii_sdk_registration() -> ::iii_sdk::RegisterFunction {
                #registration
            }
            ::iii_sdk::__private::inventory::submit! {
                ::iii_sdk::__private::FunctionDefinition::new(#id, __iii_sdk_registration)
            }
        };
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand_str(attr: &str, item: &str, start: Option<&Path>) -> String {
        expand(attr.parse().unwrap(), item.parse().unwrap(), start).to_string()
    }

    fn temp_worker(name: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("iii-sdk-fn-{}-{n}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join(manifest::WORKER_FILE), format!("name: {name}\n")).unwrap();
        dir
    }

    #[test]
    fn the_id_is_the_worker_name_and_the_function_name() {
        let dir = temp_worker("orders");
        let out = expand_str(
            "description = \"Create\"",
            "pub async fn create(p: Value) -> Result<Value, Error> { Ok(p) }",
            Some(&dir.join("src")),
        );
        assert!(out.contains("\"orders::create\""), "{out}");
        assert!(out.contains("new_async (create)"), "{out}");
        assert!(out.contains(". description (\"Create\")"), "{out}");
        // The manifest is tracked.
        assert!(out.contains("include_bytes !"), "{out}");
        assert!(out.contains("iii.worker.yaml"), "{out}");
        // A raw identifier gives the name as written, without `r#`.
        let out = expand_str(
            "",
            "fn r#type(p: Value) -> Result<Value, Error> { Ok(p) }",
            Some(&dir),
        );
        assert!(out.contains("\"orders::type\""), "{out}");
        assert!(out.contains("RegisterFunction :: new (r#type)"), "{out}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn function_id_wins_and_reads_no_manifest() {
        let out = expand_str(
            "function_id = \"billing::make\", private, observable = false, local_dispatch = false, \
             trace_payloads = false, args_format = Args, metadata = json!({}), request_format = R, response_format = S, \
             args_format_value = A, bound = json!({})",
            "fn create(p: Value, m: Option<Value>) -> Result<Value, Error> { Ok(p) }",
            None,
        );
        assert!(out.contains("\"billing::make\""), "{out}");
        assert!(!out.contains("include_bytes"), "{out}");
        for part in [
            ". observable (false)",
            ". local_dispatch (false)",
            ". trace_payloads (false)",
            ". args_format :: < Args > ()",
            ". metadata (json ! ({ }))",
            ". request_format (R)",
            ". response_format (S)",
            ". args_format_value (A)",
            ". bound (json ! ({ }))",
            ":: iii_sdk :: __private :: private (",
        ] {
            assert!(out.contains(part), "{part}: {out}");
        }
        let out = expand_str(
            "function_id = \"store::query\", trace_payloads_when = |input| input[\"db\"] == \"public\"",
            "fn query(p: Value) -> Result<Value, Error> { Ok(p) }",
            None,
        );
        assert!(
            out.contains(". trace_payloads_when (| input | input [\"db\"] == \"public\")"),
            "{out}"
        );
    }

    #[test]
    fn the_errors() {
        let dot = temp_worker("orders.v2");
        let cases: [(&str, &str, Option<&Path>, &str); 14] = [
            (
                "",
                "fn a(p: Value) -> R { p }",
                None,
                "`function_id` is required: no `iii.worker.yaml`",
            ),
            (
                "",
                "fn a(p: Value) -> R { p }",
                Some(&dot),
                "the worker name `orders.v2`",
            ),
            (
                "function_id = \"\"",
                "fn a(p: V) -> R { p }",
                None,
                "`function_id` is empty",
            ),
            (
                "function_id = \"  \"",
                "fn a(p: V) -> R { p }",
                None,
                "`function_id` is empty",
            ),
            (
                "function_id = ID",
                "fn a(p: V) -> R { p }",
                None,
                "takes a string literal",
            ),
            (
                "bound = \"read-only\", bound = \"enforced\"",
                "fn a(p: V) -> R { p }",
                None,
                "`bound` is set twice",
            ),
            (
                "description = \"a\", description = \"b\"",
                "fn a(p: V) -> R { p }",
                None,
                "`description` is set twice",
            ),
            (
                "function_id = \"a::b\", trace_payloads = false, trace_payloads_when = |_| true",
                "fn a(p: V) -> R { p }",
                None,
                "set at most one of `trace_payloads` and `trace_payloads_when`",
            ),
            (
                "function_id = \"a::b\", retries = 3",
                "fn a(p: V) -> R { p }",
                None,
                "`observable`, `local_dispatch`, `trace_payloads`",
            ),
            (
                "function_id = \"a::b\"",
                "fn a() -> R { p }",
                None,
                "takes the request",
            ),
            (
                "function_id = \"a::b\"",
                "fn a(p: V, m: M, x: X) -> R { p }",
                None,
                "takes the request",
            ),
            (
                "function_id = \"a::b\"",
                "fn a<T>(p: T) -> R { p }",
                None,
                "no generic parameters",
            ),
            (
                "function_id = \"a::b\"",
                "unsafe fn a(p: V) -> R { p }",
                None,
                "cannot be `unsafe`",
            ),
            (
                "function_id = \"a::b\"",
                "struct A;",
                None,
                "goes on a module-level `fn`",
            ),
        ];
        for (attr, item, start, message) in cases {
            let out = expand_str(attr, item, start);
            assert!(out.contains("compile_error"), "{attr} {item}: {out}");
            assert!(out.contains(message), "{attr} {item}: {message}: {out}");
            // The item stays, so that its callers compile.
            assert!(!out.contains("inventory"), "{out}");
        }
        std::fs::remove_dir_all(dot).unwrap();
    }

    #[test]
    fn function_id_is_taken_as_written() {
        // As the registration call: any id that is not empty.
        for id in ["orders", "orders.v2::create", "a b"] {
            let out = expand_str(
                &format!("function_id = \"{id}\""),
                "fn a(p: V) -> R { p }",
                None,
            );
            assert!(!out.contains("compile_error"), "{id}: {out}");
            assert!(out.contains(&format!("\"{id}\"")), "{id}: {out}");
        }
    }

    #[test]
    fn a_method_is_refused() {
        let out = expand_str(
            "function_id = \"a::b\"",
            "fn a(&self, p: V) -> R { p }",
            None,
        );
        assert!(out.contains("not on a method"), "{out}");
    }

    #[test]
    fn a_function_name_that_is_not_an_id_part() {
        let dir = temp_worker("orders");
        let out = expand_str("", "fn café(p: V) -> R { p }", Some(&dir));
        assert!(out.contains("the function name `café`"), "{out}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
