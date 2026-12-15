//! The contract registration of every exported declaration, which only
//! native builds compile: discovery reads the contract from them, and the
//! Wasm module carries none.

use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};

/// Submit a definition to the registry through `registration`, the
/// registry's type for the kind of declaration, such as
/// `FunctionRegistration`. `definition` is the body of the function that
/// builds it, which returns `returns`.
pub(crate) fn submit(
    registration: &str,
    returns: &TokenStream2,
    definition: &TokenStream2,
) -> TokenStream2 {
    let registration = format_ident!("{registration}");
    quote! {
        #[cfg(not(target_arch = "wasm32"))]
        const _: () = {
            #[cold]
            #[inline(never)]
            fn __bimetal_registration() -> #returns {
                #definition
            }
            ::bimetal::__private::inventory::submit! {
                ::bimetal::registry::#registration(__bimetal_registration)
            }
        };
    }
}

/// Submit the definition of the type `name`, whose static identity `id` and
/// whose `docs` (`Option<&'static str>`) and `shape` are expressions. `owner`,
/// a static string expression, is how a problem with the default of a field
/// names the declaration; `shape` reads it as `__bimetal_owner` and adds such
/// problems to `__bimetal_problems`.
pub(crate) fn submit_type(
    name: &str,
    id: &TokenStream2,
    owner: &TokenStream2,
    docs: &TokenStream2,
    shape: &TokenStream2,
) -> TokenStream2 {
    quote! {
        #[cfg(not(target_arch = "wasm32"))]
        const _: () = {
            #[cold]
            #[inline(never)]
            fn __bimetal_registration(
                __bimetal_problems: &mut ::std::vec::Vec<::std::string::String>,
            ) -> ::bimetal::ir::TypeDef {
                let __bimetal_owner: &'static ::core::primitive::str = #owner;
                ::bimetal::registry::type_def(
                    env!("CARGO_PKG_NAME"),
                    module_path!(),
                    #id,
                    #name,
                    #docs,
                    #shape,
                )
            }
            ::bimetal::__private::inventory::submit! {
                ::bimetal::registry::TypeRegistration(__bimetal_registration)
            }
        };
    }
}
