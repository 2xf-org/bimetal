//! How parameters and return values cross into each host: as their types'
//! crossings say, through Serde or as resources, or directly as Arrow values,
//! bytes, and numeric buffers.

use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

use crate::export::host_backend::{HostBackend, HostValue, Instance, SyncLocks};
use crate::types::{self, DirectType, Param, ParamValue, ResourceShape, ReturnValue, Returns};

/// One host-wrapper parameter.
pub(super) struct WrapperParam {
    /// The parameter as the wrapper declares it, in the host's type.
    pub(super) declaration: TokenStream2,
    /// Statements that rebind the parameter to its owned Rust value; empty
    /// when the host already passes that value.
    pub(super) decode: TokenStream2,
    /// Statements that lend a borrowed argument to a synchronous call after
    /// `decode`, locking a resource's value; empty for any other argument.
    pub(super) lock: TokenStream2,
    /// Statements that wait for a borrowed argument inside an async call's
    /// future after `decode`, locking a resource's value; empty for any other
    /// argument.
    pub(super) wait: TokenStream2,
    /// Whether `decode` reads `__bimetal_reached`.
    pub(super) uses_reached: bool,
    /// Whether `decode` or `lock` can fail with `?`.
    pub(super) fallible: bool,
}

/// Concrete built-in scalar or string type that crosses hosts directly without
/// going through Serde.
#[derive(Clone, Copy)]
enum DirectScalar {
    Bool,
    I8,
    I16,
    I32,
    U8,
    U16,
    U32,
    I64,
    U64,
    Isize,
    Usize,
    F32,
    F64,
    String,
}

impl DirectScalar {
    fn from_type(ty: &syn::Type) -> Option<Self> {
        match types::scalar_name(ty)?.as_str() {
            "bool" => Some(Self::Bool),
            "i8" => Some(Self::I8),
            "i16" => Some(Self::I16),
            "i32" => Some(Self::I32),
            "u8" => Some(Self::U8),
            "u16" => Some(Self::U16),
            "u32" => Some(Self::U32),
            "i64" => Some(Self::I64),
            "u64" => Some(Self::U64),
            "isize" => Some(Self::Isize),
            "usize" => Some(Self::Usize),
            "f32" => Some(Self::F32),
            "f64" => Some(Self::F64),
            "String" | "str" => Some(Self::String),
            _ => None,
        }
    }

    /// The wasm-bindgen return type for this value, preserving 64-bit `BigInt`
    /// for `isize`/`usize` on `wasm32`.
    fn return_type(self) -> TokenStream2 {
        match self {
            Self::Bool => quote!(::core::primitive::bool),
            Self::I8 => quote!(::core::primitive::i8),
            Self::I16 => quote!(::core::primitive::i16),
            Self::I32 => quote!(::core::primitive::i32),
            Self::U8 => quote!(::core::primitive::u8),
            Self::U16 => quote!(::core::primitive::u16),
            Self::U32 => quote!(::core::primitive::u32),
            Self::I64 | Self::Isize => quote!(::core::primitive::i64),
            Self::U64 | Self::Usize => quote!(::core::primitive::u64),
            Self::F32 => quote!(::core::primitive::f32),
            Self::F64 => quote!(::core::primitive::f64),
            Self::String => quote!(::std::string::String),
        }
    }

    /// Expression converting `__bimetal_value` into [`Self::return_type`].
    fn return_expr(self, value: &ReturnValue<'_>) -> TokenStream2 {
        match self {
            Self::String => {
                if value.borrowed {
                    quote!(::std::borrow::ToOwned::to_owned(__bimetal_value))
                } else {
                    quote!(__bimetal_value)
                }
            }
            Self::Isize => {
                let raw = if value.borrowed {
                    quote!(*__bimetal_value)
                } else {
                    quote!(__bimetal_value)
                };
                quote!(#raw as ::core::primitive::i64)
            }
            Self::Usize => {
                let raw = if value.borrowed {
                    quote!(*__bimetal_value)
                } else {
                    quote!(__bimetal_value)
                };
                quote!(#raw as ::core::primitive::u64)
            }
            _ => {
                if value.borrowed {
                    quote!(*__bimetal_value)
                } else {
                    quote!(__bimetal_value)
                }
            }
        }
    }
}

/// Concrete `Vec<T>` / `[T]` of built-in primitives that Python reads and builds
/// directly through CPython's list C-API without Serde.
#[derive(Clone, Copy)]
enum DirectVec {
    I32,
    I64,
    U32,
    U64,
    F32,
    F64,
    String,
}

impl DirectVec {
    fn from_type(ty: &syn::Type) -> Option<Self> {
        let item = match ty {
            syn::Type::Slice(slice) => slice.elem.as_ref(),
            _ => types::vec_item(ty)?,
        };
        match types::scalar_name(item)?.as_str() {
            "i32" => Some(Self::I32),
            "i64" => Some(Self::I64),
            "u32" => Some(Self::U32),
            "u64" => Some(Self::U64),
            "f32" => Some(Self::F32),
            "f64" => Some(Self::F64),
            "String" => Some(Self::String),
            _ => None,
        }
    }

    fn element_type(self) -> TokenStream2 {
        match self {
            Self::I32 => quote!(::core::primitive::i32),
            Self::I64 => quote!(::core::primitive::i64),
            Self::U32 => quote!(::core::primitive::u32),
            Self::U64 => quote!(::core::primitive::u64),
            Self::F32 => quote!(::core::primitive::f32),
            Self::F64 => quote!(::core::primitive::f64),
            Self::String => quote!(::std::string::String),
        }
    }
}

/// Plan how `param` crosses from `backend` into Rust. Its argument errors name
/// `callable`, as the host's callers write it, and the parameter, and an
/// argument that crosses through Serde is checked against the field rules
/// inside it.
pub(super) fn wrapper_param(
    param: &Param<'_>,
    backend: HostBackend,
    is_async: bool,
    callable: &str,
) -> WrapperParam {
    let ident = param.ident;
    let convert = backend.convert();
    let name = backend.labels().parameter(param);
    let parameter = quote!(&#convert::Parameter {
        callable: #callable,
        name: #name,
    });
    let host_value = backend.host_value();
    let byte_vector = quote!(#ident: ::std::vec::Vec<::core::primitive::u8>);
    let (declaration, decode, fallible) = match (&param.value, &host_value) {
        (ParamValue::Value(ty), _) => {
            return value_param(param, ty, backend, is_async, callable, &parameter);
        }
        (ParamValue::Resource { value, shape }, _) => {
            return resource_param(
                param, value, *shape, backend, is_async, callable, &parameter,
            );
        }
        (ParamValue::Callback(ty), host_value) if matches!(backend, HostBackend::Python) => {
            let argument = host_value.argument();
            (
                quote!(#ident: #argument),
                quote! {
                    let #ident: #ty = {
                        static __BIMETAL_PLANS: #convert::CallbackPlans =
                            #convert::CallbackPlans::new();
                        #convert::callback_from_host(#ident, &__BIMETAL_PLANS, #parameter)?
                    };
                },
                true,
            )
        }
        (ParamValue::Callback(ty), host_value) => {
            let argument = host_value.argument();
            (
                quote!(#ident: #argument),
                quote!(let #ident: #ty = #convert::callback_from_host(#ident, #parameter)?;),
                true,
            )
        }
        (ParamValue::Direct(direct), HostValue::Object { argument, .. }) => {
            let decode = match direct {
                DirectType::Arrow { value } => {
                    quote!(let #ident: #value = #convert::arrow_from_host(#ident, #parameter)?;)
                }
                DirectType::FixedBytes { length } => quote! {
                    let #ident: [::core::primitive::u8; #length] =
                        #convert::fixed_bytes_from_host::<{ #length }>(#ident, #parameter)?;
                },
                DirectType::Bytes => {
                    quote!(let #ident = #convert::bytes_from_host(#ident, #parameter)?;)
                }
                DirectType::Buffer { element, .. } => quote! {
                    let #ident = #convert::buffer_from_host::<#element>(#ident, #parameter)?;
                },
            };
            (quote!(#ident: #argument), decode, true)
        }
        (ParamValue::Direct(direct), HostValue::Bindgen) => match direct {
            // An Arrow value arrives as `[meta, ...buffers]`, or a stream as
            // the source object that the generated JavaScript made.
            DirectType::Arrow { value } => (
                quote!(#ident: ::bimetal::__private::wasm_bindgen::JsValue),
                quote!(let #ident: #value = #convert::arrow_from_host(#ident, #parameter)?;),
                true,
            ),
            DirectType::FixedBytes { length } => (
                byte_vector,
                quote! {
                    let #ident: [::core::primitive::u8; #length] =
                        #convert::fixed_bytes_from_host(#ident, #parameter)?;
                },
                true,
            ),
            // wasm-bindgen copies a slice argument into an owned box either
            // way, so taking the vector costs nothing and lets an async call
            // keep it.
            DirectType::Bytes => (byte_vector, TokenStream2::new(), false),
            DirectType::Buffer { element, .. } => (
                quote!(#ident: ::std::vec::Vec<#element>),
                TokenStream2::new(),
                false,
            ),
        },
    };
    WrapperParam {
        declaration,
        decode,
        lock: TokenStream2::new(),
        wait: TokenStream2::new(),
        uses_reached: false,
        fallible,
    }
}

/// Plan how an argument of type `ty`, or `&ty` when the call borrows it,
/// crosses from `backend` as its type's crossing says, through Serde or as a
/// resource. A borrowed resource is locked after every argument has decoded in
/// a synchronous call, and in its future in an async one.
fn value_param(
    param: &Param<'_>,
    ty: &syn::Type,
    backend: HostBackend,
    is_async: bool,
    callable: &str,
    parameter: &TokenStream2,
) -> WrapperParam {
    let ident = param.ident;
    let convert = backend.convert();
    if matches!(backend, HostBackend::Wasm)
        && let Some(direct) = DirectScalar::from_type(ty)
    {
        return wasm_direct_param(ident, direct, &convert, parameter);
    }
    if matches!(backend, HostBackend::Node)
        && let Some(direct) = DirectScalar::from_type(ty)
    {
        return node_direct_param(
            ident,
            direct,
            &convert,
            &backend.host_value().argument(),
            parameter,
        );
    }
    if matches!(backend, HostBackend::Python) {
        if let Some(direct) = DirectScalar::from_type(ty) {
            return python_direct_param(
                ident,
                direct,
                &convert,
                &backend.host_value().argument(),
                parameter,
            );
        }
        if let Some(direct) = DirectVec::from_type(ty) {
            let argument = backend.host_value().argument();
            let element = direct.element_type();
            return WrapperParam {
                declaration: quote!(#ident: #argument),
                decode: quote! {
                    let #ident: ::std::vec::Vec<#element> =
                        #convert::vec_from_host::<#element>(#ident, #parameter)?;
                },
                lock: TokenStream2::new(),
                wait: TokenStream2::new(),
                uses_reached: false,
                fallible: true,
            };
        }
    }
    let argument = backend.host_value().argument();
    let crossing = quote!(<#ty as ::bimetal::ContractType>::Crossing);
    // Python reads a value that crosses through Serde by a plan of its
    // contract type, built once at each call site.
    let (plan, arguments) = match backend {
        HostBackend::Python => (
            quote!(static __BIMETAL_PLAN: #convert::ValuePlan = #convert::ValuePlan::new();),
            quote!(#ident, &__BIMETAL_PLAN, #parameter, &mut __bimetal_reached),
        ),
        HostBackend::Node | HostBackend::Wasm => (
            TokenStream2::new(),
            quote!(#ident, #parameter, &mut __bimetal_reached),
        ),
    };
    let lend = quote!(<#crossing as #convert::Lend<#ty>>);
    let (decode, lock, wait) = match (param.borrowed, is_async) {
        (false, _) => {
            let take = quote!(<#crossing as #convert::Take<#ty>>);
            (
                quote!(#take::decode),
                TokenStream2::new(),
                TokenStream2::new(),
            )
        }
        (true, false) => {
            let context = lock_context(backend);
            // The shadowed binding keeps the value alive under the guard.
            let lock = quote!(let #ident = #lend::lock(#context &#ident, #callable)?;);
            (quote!(#lend::decode), lock, TokenStream2::new())
        }
        (true, true) => (
            quote!(#lend::decode_async),
            TokenStream2::new(),
            quote!(let #ident = #ident.await;),
        ),
    };
    WrapperParam {
        declaration: quote!(#ident: #argument),
        decode: quote! {
            let #ident = {
                #plan
                #decode(#arguments)?
            };
        },
        lock,
        wait,
        uses_reached: true,
        fallible: true,
    }
}

/// Plan a direct wasm-bindgen scalar or string parameter.
fn wasm_direct_param(
    ident: &syn::Ident,
    direct: DirectScalar,
    convert: &TokenStream2,
    parameter: &TokenStream2,
) -> WrapperParam {
    let (declaration, decode, fallible) = match direct {
        DirectScalar::Bool => (
            quote!(#ident: ::core::primitive::bool),
            TokenStream2::new(),
            false,
        ),
        DirectScalar::F32 => (
            quote!(#ident: ::core::primitive::f32),
            TokenStream2::new(),
            false,
        ),
        DirectScalar::F64 => (
            quote!(#ident: ::core::primitive::f64),
            TokenStream2::new(),
            false,
        ),
        DirectScalar::I64 => (
            quote!(#ident: ::core::primitive::i64),
            TokenStream2::new(),
            false,
        ),
        DirectScalar::U64 => (
            quote!(#ident: ::core::primitive::u64),
            TokenStream2::new(),
            false,
        ),
        DirectScalar::String => (
            quote!(#ident: ::std::string::String),
            TokenStream2::new(),
            false,
        ),
        DirectScalar::Isize => (
            quote!(#ident: ::core::primitive::i64),
            quote!(let #ident: ::core::primitive::isize = #convert::isize_from_i64(#ident, #parameter)?;),
            true,
        ),
        DirectScalar::Usize => (
            quote!(#ident: ::core::primitive::u64),
            quote!(let #ident: ::core::primitive::usize = #convert::usize_from_u64(#ident, #parameter)?;),
            true,
        ),
        DirectScalar::I8
        | DirectScalar::I16
        | DirectScalar::I32
        | DirectScalar::U8
        | DirectScalar::U16
        | DirectScalar::U32 => {
            let rust_ty = direct.return_type();
            (
                quote!(#ident: ::core::primitive::f64),
                quote!(let #ident: #rust_ty = #convert::int_from_f64(#ident, #parameter)?;),
                true,
            )
        }
    };
    WrapperParam {
        declaration,
        decode,
        lock: TokenStream2::new(),
        wait: TokenStream2::new(),
        uses_reached: false,
        fallible,
    }
}

/// Plan a direct 1-call Node-API scalar or string parameter.
fn node_direct_param(
    ident: &syn::Ident,
    direct: DirectScalar,
    convert: &TokenStream2,
    argument: &TokenStream2,
    parameter: &TokenStream2,
) -> WrapperParam {
    let decode = match direct {
        DirectScalar::Bool => quote!(let #ident = #convert::bool_from_host(#ident, #parameter)?;),
        DirectScalar::I8 => {
            quote!(let #ident: ::core::primitive::i8 = #convert::signed_from_host(#ident, #parameter)?;)
        }
        DirectScalar::I16 => {
            quote!(let #ident: ::core::primitive::i16 = #convert::signed_from_host(#ident, #parameter)?;)
        }
        DirectScalar::I32 => {
            quote!(let #ident: ::core::primitive::i32 = #convert::signed_from_host(#ident, #parameter)?;)
        }
        DirectScalar::U8 => {
            quote!(let #ident: ::core::primitive::u8 = #convert::unsigned_from_host(#ident, #parameter)?;)
        }
        DirectScalar::U16 => {
            quote!(let #ident: ::core::primitive::u16 = #convert::unsigned_from_host(#ident, #parameter)?;)
        }
        DirectScalar::U32 => {
            quote!(let #ident: ::core::primitive::u32 = #convert::unsigned_from_host(#ident, #parameter)?;)
        }
        DirectScalar::I64 => quote!(let #ident = #convert::i64_from_host(#ident, #parameter)?;),
        DirectScalar::U64 => quote!(let #ident = #convert::u64_from_host(#ident, #parameter)?;),
        DirectScalar::Isize => quote!(let #ident = #convert::isize_from_host(#ident, #parameter)?;),
        DirectScalar::Usize => quote!(let #ident = #convert::usize_from_host(#ident, #parameter)?;),
        DirectScalar::F32 => quote!(let #ident = #convert::f32_from_host(#ident, #parameter)?;),
        DirectScalar::F64 => quote!(let #ident = #convert::f64_from_host(#ident, #parameter)?;),
        DirectScalar::String => {
            quote!(let #ident = #convert::string_from_host(#ident, #parameter)?;)
        }
    };
    WrapperParam {
        declaration: quote!(#ident: #argument),
        decode,
        lock: TokenStream2::new(),
        wait: TokenStream2::new(),
        uses_reached: false,
        fallible: true,
    }
}

/// Plan a direct non-Serde Python scalar or string parameter.
fn python_direct_param(
    ident: &syn::Ident,
    direct: DirectScalar,
    convert: &TokenStream2,
    argument: &TokenStream2,
    parameter: &TokenStream2,
) -> WrapperParam {
    let decode = match direct {
        DirectScalar::Bool => quote!(let #ident = #convert::bool_from_host(#ident, #parameter)?;),
        DirectScalar::I64 => quote!(let #ident = #convert::i64_from_host(#ident, #parameter)?;),
        DirectScalar::U64 => quote!(let #ident = #convert::u64_from_host(#ident, #parameter)?;),
        DirectScalar::F64 => quote!(let #ident = #convert::f64_from_host(#ident, #parameter)?;),
        DirectScalar::String => {
            quote!(let #ident = #convert::string_from_host(#ident, #parameter)?;)
        }
        DirectScalar::I8 => {
            quote!(let #ident: ::core::primitive::i8 = #convert::scalar_from_host(#ident, #parameter)?;)
        }
        DirectScalar::I16 => {
            quote!(let #ident: ::core::primitive::i16 = #convert::scalar_from_host(#ident, #parameter)?;)
        }
        DirectScalar::I32 => {
            quote!(let #ident: ::core::primitive::i32 = #convert::scalar_from_host(#ident, #parameter)?;)
        }
        DirectScalar::U8 => {
            quote!(let #ident: ::core::primitive::u8 = #convert::scalar_from_host(#ident, #parameter)?;)
        }
        DirectScalar::U16 => {
            quote!(let #ident: ::core::primitive::u16 = #convert::scalar_from_host(#ident, #parameter)?;)
        }
        DirectScalar::U32 => {
            quote!(let #ident: ::core::primitive::u32 = #convert::scalar_from_host(#ident, #parameter)?;)
        }
        DirectScalar::Isize => {
            quote!(let #ident: ::core::primitive::isize = #convert::scalar_from_host(#ident, #parameter)?;)
        }
        DirectScalar::Usize => {
            quote!(let #ident: ::core::primitive::usize = #convert::scalar_from_host(#ident, #parameter)?;)
        }
        DirectScalar::F32 => {
            quote!(let #ident: ::core::primitive::f32 = #convert::scalar_from_host(#ident, #parameter)?;)
        }
    };
    WrapperParam {
        declaration: quote!(#ident: #argument),
        decode,
        lock: TokenStream2::new(),
        wait: TokenStream2::new(),
        uses_reached: false,
        fallible: true,
    }
}

/// Plan a direct 1-call Node-API scalar or string return expression.
fn node_direct_return(
    direct: DirectScalar,
    value: &ReturnValue<'_>,
    convert: &TokenStream2,
    context: Option<&TokenStream2>,
) -> TokenStream2 {
    if matches!(direct, DirectScalar::String) {
        let reference = value.reference();
        return quote!(#convert::str_to_host(#context #reference));
    }
    let raw = if value.borrowed {
        quote!(*__bimetal_value)
    } else {
        quote!(__bimetal_value)
    };
    match direct {
        DirectScalar::Bool => quote!(#convert::bool_to_host(#context #raw)),
        DirectScalar::I8 | DirectScalar::I16 | DirectScalar::I32 => {
            quote!(#convert::i32_to_host(#context ::core::primitive::i32::from(#raw)))
        }
        DirectScalar::U8 | DirectScalar::U16 | DirectScalar::U32 => {
            quote!(#convert::u32_to_host(#context ::core::primitive::u32::from(#raw)))
        }
        DirectScalar::I64 => quote!(#convert::i64_to_host(#context #raw)),
        DirectScalar::Isize => {
            quote!(#convert::i64_to_host(#context #raw as ::core::primitive::i64))
        }
        DirectScalar::U64 => quote!(#convert::u64_to_host(#context #raw)),
        DirectScalar::Usize => {
            quote!(#convert::u64_to_host(#context #raw as ::core::primitive::u64))
        }
        DirectScalar::F32 | DirectScalar::F64 => {
            quote!(#convert::f64_to_host(#context ::core::primitive::f64::from(#raw)))
        }
        DirectScalar::String => unreachable!("handled above"),
    }
}

/// Plan a direct non-Serde Python scalar or string return expression.
fn python_direct_return(
    direct: DirectScalar,
    value: &ReturnValue<'_>,
    convert: &TokenStream2,
    context: Option<&TokenStream2>,
) -> TokenStream2 {
    if matches!(direct, DirectScalar::String) {
        let reference = value.reference();
        return quote!(#convert::str_to_host(#context #reference));
    }
    let raw = if value.borrowed {
        quote!(*__bimetal_value)
    } else {
        quote!(__bimetal_value)
    };
    match direct {
        DirectScalar::Bool => quote!(#convert::bool_to_host(#context #raw)),
        DirectScalar::I8 | DirectScalar::I16 | DirectScalar::I32 | DirectScalar::I64 => {
            quote!(#convert::i64_to_host(#context ::core::primitive::i64::from(#raw)))
        }
        DirectScalar::Isize => {
            quote!(#convert::i64_to_host(#context #raw as ::core::primitive::i64))
        }
        DirectScalar::U8 | DirectScalar::U16 | DirectScalar::U32 | DirectScalar::U64 => {
            quote!(#convert::u64_to_host(#context ::core::primitive::u64::from(#raw)))
        }
        DirectScalar::Usize => {
            quote!(#convert::u64_to_host(#context #raw as ::core::primitive::u64))
        }
        DirectScalar::F32 | DirectScalar::F64 => {
            quote!(#convert::f64_to_host(#context ::core::primitive::f64::from(#raw)))
        }
        DirectScalar::String => unreachable!("handled above"),
    }
}

/// Plan how a resource argument borrowed as `&mut T` or `Option<&T>` crosses
/// from `backend`: its host object gives up the shared value, which a
/// synchronous call locks as `shape` says after every argument has decoded,
/// and an async call in its future.
///
/// A call that reaches one resource twice fails rather than waits for itself.
#[allow(
    clippy::too_many_arguments,
    reason = "the planner's context, spelled out once for this one kind of parameter"
)]
fn resource_param(
    param: &Param<'_>,
    value: &syn::Type,
    shape: ResourceShape,
    backend: HostBackend,
    is_async: bool,
    callable: &str,
    parameter: &TokenStream2,
) -> WrapperParam {
    let ident = param.ident;
    let convert = backend.convert();
    let argument = backend.host_value().argument();
    let exclusive = shape == ResourceShape::Exclusive;
    let reach = match (exclusive, is_async) {
        (true, true) => quote!(write_owned),
        (false, true) => quote!(read_owned),
        (_, false) => quote!(get),
    };
    let from_host = match shape {
        ResourceShape::Exclusive => quote!(resource_from_host),
        ResourceShape::Optional => quote!(optional_resource_from_host),
    };
    let decode = quote! {
        let #ident = #convert::#from_host(
            #ident,
            #parameter,
            &mut __bimetal_reached,
            ::bimetal::runtime::Resource::<#value>::#reach,
        )?;
    };
    // In the synchronous arms, the shadowed binding keeps the value alive under
    // the guard.
    let (lock, wait) = match (shape, is_async) {
        (ResourceShape::Exclusive, false) => {
            let held = sync_lock(backend, &quote!(#ident), true, callable);
            (quote!(let mut #ident = #held;), TokenStream2::new())
        }
        (ResourceShape::Optional, false) => {
            let held = sync_lock(backend, &quote!(__bimetal_shared), false, callable);
            let lock = quote! {
                let #ident = match &#ident {
                    ::core::option::Option::Some(__bimetal_shared) => {
                        ::core::option::Option::Some(#held)
                    }
                    ::core::option::Option::None => ::core::option::Option::None,
                };
            };
            (lock, TokenStream2::new())
        }
        (ResourceShape::Exclusive, true) => {
            (TokenStream2::new(), quote!(let mut #ident = #ident.await;))
        }
        (ResourceShape::Optional, true) => {
            let wait = quote! {
                let #ident = match #ident {
                    ::core::option::Option::Some(__bimetal_waiting) => {
                        ::core::option::Option::Some(__bimetal_waiting.await)
                    }
                    ::core::option::Option::None => ::core::option::Option::None,
                };
            };
            (TokenStream2::new(), wait)
        }
    };
    WrapperParam {
        declaration: quote!(#ident: #argument),
        decode,
        lock,
        wait,
        uses_reached: true,
        fallible: true,
    }
}

/// The expression that a synchronous call named `callable` locks the value
/// `shared` with, through the host's `write` if `exclusive` and its `read`
/// otherwise. It evaluates to the guard, or returns that function's error.
pub(super) fn sync_lock(
    backend: HostBackend,
    shared: &TokenStream2,
    exclusive: bool,
    callable: &str,
) -> TokenStream2 {
    let convert = backend.convert();
    let lock = if exclusive {
        quote!(write)
    } else {
        quote!(read)
    };
    let context = lock_context(backend);
    quote!(#convert::#lock(#context &#shared, #callable)?)
}

/// The host context that a synchronous lock takes first, followed by a
/// comma: Python's interpreter token, which a busy lock releases while it
/// waits. Hosts that cannot wait take none.
fn lock_context(backend: HostBackend) -> Option<TokenStream2> {
    matches!(backend.sync_locks(), SyncLocks::Detach).then(|| {
        let context = backend.context();
        quote!(#context,)
    })
}

/// Generated wrapper return type and the statements that produce it from
/// `__bimetal_result`, the value the Rust call returned.
pub(super) struct HostReturnPlan {
    /// The host type of a successful synchronous return.
    pub(super) ty: TokenStream2,
    /// Statements that evaluate to `Ok` with a value of `ty`, or to the
    /// host's error.
    pub(super) body: TokenStream2,
    /// Statements that evaluate directly to a value of `ty`, present only when
    /// converting the return value cannot fail and the Rust call is infallible.
    pub(super) infallible_body: Option<TokenStream2>,
}

/// Plan how a call's result crosses into `backend`. A value that crosses
/// through Serde is checked against the field rules inside it, and a
/// violation names `callable`, as the host's callers write it.
pub(super) fn return_plan(
    returns: &Returns<'_>,
    backend: HostBackend,
    is_async: bool,
    callable: &str,
) -> HostReturnPlan {
    let host_value = backend.host_value();
    let convert = backend.convert();
    let context = backend.context().map(|context| quote!(#context,));
    let (ty, success, direct_value) = match (&returns.direct, &returns.value) {
        (Some(direct), Some(value)) => {
            let owned = value.owned();
            let reference = value.reference();
            let (ty, success, value_expr) = match (direct, &host_value) {
                (DirectType::Arrow { .. }, HostValue::Object { result, .. }) => (
                    result.clone(),
                    quote!(#convert::arrow_to_host(#context #owned)),
                    None,
                ),
                (DirectType::Arrow { .. }, _) => (
                    quote!(::bimetal::__private::wasm_bindgen::JsValue),
                    quote!(#convert::arrow_to_host(#owned)),
                    None,
                ),
                // Python copies the values once, into its own object.
                (
                    DirectType::Bytes | DirectType::FixedBytes { .. },
                    HostValue::Object { result, .. },
                ) => (
                    result.clone(),
                    quote!(Ok(#convert::bytes_to_host(#context #reference))),
                    None,
                ),
                (DirectType::Buffer { element, .. }, HostValue::Object { result, .. }) => {
                    let call = match backend {
                        HostBackend::Python => {
                            quote!(#convert::buffer_to_host::<#element>(#context #reference))
                        }
                        HostBackend::Node | HostBackend::Wasm => {
                            quote!(Ok(#convert::buffer_to_host::<#element>(#context #reference)))
                        }
                    };
                    (result.clone(), call, None)
                }
                // wasm-bindgen returns a vector.
                (direct, _) => {
                    let element = direct.element().expect("Arrow values return above");
                    let vector = value.vector();
                    (
                        quote!(::std::vec::Vec<#element>),
                        quote!(Ok(#vector)),
                        Some(vector),
                    )
                }
            };
            if returns.optional {
                let (opt_ty, opt_success) =
                    optional_success(&host_value, &convert, context.as_ref(), &ty, &success);
                (opt_ty, opt_success, None)
            } else {
                (ty, success, value_expr)
            }
        }
        (None, None) if matches!(backend, HostBackend::Wasm) => {
            if is_async {
                (
                    quote!(::bimetal::__private::wasm_bindgen::JsValue),
                    quote!({
                        let () = __bimetal_value;
                        Ok(::bimetal::__private::wasm_bindgen::JsValue::UNDEFINED)
                    }),
                    None,
                )
            } else {
                (
                    quote!(()),
                    quote!({
                        let () = __bimetal_value;
                        Ok(())
                    }),
                    Some(quote!(())),
                )
            }
        }
        (None, Some(value))
            if matches!(backend, HostBackend::Wasm)
                && DirectScalar::from_type(value.ty).is_some() =>
        {
            let direct = DirectScalar::from_type(value.ty).expect("checked is_some above");
            let ty = direct.return_type();
            let expr = direct.return_expr(value);
            (ty, quote!(Ok(#expr)), Some(expr))
        }
        (None, None) if matches!(backend, HostBackend::Node | HostBackend::Python) => (
            host_value.result(),
            quote!({
                let () = __bimetal_value;
                #convert::none(#context)
            }),
            None,
        ),
        (None, Some(value))
            if matches!(backend, HostBackend::Node)
                && DirectScalar::from_type(value.ty).is_some() =>
        {
            let direct = DirectScalar::from_type(value.ty).expect("checked is_some above");
            let call = node_direct_return(direct, value, &convert, context.as_ref());
            (host_value.result(), call, None)
        }
        (None, Some(value))
            if matches!(backend, HostBackend::Python)
                && DirectScalar::from_type(value.ty).is_some() =>
        {
            let direct = DirectScalar::from_type(value.ty).expect("checked is_some above");
            let call = python_direct_return(direct, value, &convert, context.as_ref());
            (host_value.result(), call, None)
        }
        (None, Some(value))
            if matches!(backend, HostBackend::Python)
                && DirectVec::from_type(value.ty).is_some() =>
        {
            let direct = DirectVec::from_type(value.ty).expect("checked is_some above");
            let element = direct.element_type();
            let reference = value.reference();
            (
                host_value.result(),
                quote!(#convert::vec_to_host::<#element>(#context #reference)),
                None,
            )
        }
        // Other values cross through Serde (or as resources). Python follows a
        // plan built once at each call site.
        _ => {
            let serde = quote!(::bimetal::crossing::Serde);
            let crossing = returns.crossing.as_ref().unwrap_or(&serde);
            let to_host = quote!(<#crossing as #convert::Return<_>>::to_host);
            let success = match backend {
                HostBackend::Python => quote! {{
                    static __BIMETAL_PLAN: #convert::ValuePlan = #convert::ValuePlan::new();
                    #to_host(#context &__BIMETAL_PLAN, __bimetal_value, #callable)
                }},
                HostBackend::Node | HostBackend::Wasm => {
                    quote!(#to_host(#context __bimetal_value, #callable))
                }
            };
            (host_value.result(), success, None)
        }
    };
    let infallible_body = if returns.error.is_none() {
        direct_value.map(|expr| {
            if returns.value.is_none() {
                quote!(let () = __bimetal_result;)
            } else {
                quote! {
                    let __bimetal_value = __bimetal_result;
                    #expr
                }
            }
        })
    } else {
        None
    };
    HostReturnPlan {
        ty,
        body: result_body(returns.error.is_some(), backend, &success),
        infallible_body,
    }
}

/// Wrap the plan of a direct value in `Option`: `ty` and `success` read
/// `__bimetal_value` as the value inside.
fn optional_success(
    host_value: &HostValue,
    convert: &TokenStream2,
    context: Option<&TokenStream2>,
    ty: &TokenStream2,
    success: &TokenStream2,
) -> (TokenStream2, TokenStream2) {
    match host_value {
        HostValue::Object { .. } => (
            ty.clone(),
            quote! {
                match __bimetal_value {
                    ::core::option::Option::Some(__bimetal_value) => #success,
                    ::core::option::Option::None => #convert::none(#context),
                }
            },
        ),
        HostValue::Bindgen => (
            quote!(::core::option::Option<#ty>),
            quote! {
                match __bimetal_value {
                    ::core::option::Option::Some(__bimetal_value) => {
                        let __bimetal_converted: ::std::result::Result<
                            #ty,
                            ::bimetal::__private::wasm_bindgen::JsValue,
                        > = #success;
                        __bimetal_converted.map(::core::option::Option::Some)
                    }
                    ::core::option::Option::None => {
                        ::std::result::Result::Ok(::core::option::Option::None)
                    }
                }
            },
        ),
    }
}

/// Plan a constructor return, which wraps the new value in the host object.
pub(super) fn constructor_return_plan(
    returns: &Returns<'_>,
    backend: HostBackend,
) -> HostReturnPlan {
    let object = quote!(Self {
        inner: ::bimetal::runtime::Resource::new(__bimetal_value)
    });
    let (ty, success) = match backend.instance() {
        Instance::Class => (quote!(Self), quote!(Ok(#object))),
        Instance::Value { runtime } => {
            let context = backend.context();
            (
                backend.host_value().result(),
                quote!(#runtime::instance(#context, #object)),
            )
        }
    };
    HostReturnPlan {
        ty,
        body: result_body(returns.error.is_some(), backend, &success),
        infallible_body: None,
    }
}

/// Bind the Rust call's successful value to `__bimetal_value` and evaluate
/// `success`, translating a typed error first when the call returns `Result`.
fn result_body(fallible: bool, backend: HostBackend, success: &TokenStream2) -> TokenStream2 {
    let convert = backend.convert();
    if fallible {
        quote! {
            match __bimetal_result {
                Ok(__bimetal_value) => #success,
                Err(__bimetal_error) => Err(#convert::contract_error(&__bimetal_error)),
            }
        }
    } else {
        quote! {
            let __bimetal_value = __bimetal_result;
            #success
        }
    }
}
