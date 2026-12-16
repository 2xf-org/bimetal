//! Expansion of the `Model` derive.
//!
//! The expansion produces a `ContractType` implementation, which checks the
//! model's field rules, and an inventory registration of the model's shape.
//! All structural validation is completed before token emission. Only the
//! compiled library knows the default of a field, so the registration reads
//! it there.

use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::spanned::Spanned;
use syn::visit_mut::VisitMut;
use syn::{
    Attribute, Data, DataEnum, DataStruct, DeriveInput, Fields, FieldsNamed, Ident, Variant,
};

use crate::attributes::{self, SerdeContainer, SerdeRenameRule};
use crate::registration;
use crate::types::{self, FieldOptions, ModelField};

/// A model's contract shape, and the body of its `check_rules`, or `None` when
/// the model has no fields to check.
struct ModelShape {
    /// The construction of the model's `bimetal::ir::TypeShape`.
    shape: TokenStream2,
    /// The statements of `ContractType::check_rules`.
    check: Option<TokenStream2>,
}

/// Expand a `Model` derive into contract identity and lazy registration.
///
/// A derive that fails also implements `ContractType`, with a body that never
/// runs, so that the compiler reports the derive's error alone rather than
/// also every export that uses the type.
pub(super) fn expand_type(input: &DeriveInput) -> TokenStream2 {
    expand(input).unwrap_or_else(|error| {
        let error = error.into_compile_error();
        let ident = &input.ident;
        let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
        quote! {
            #error
            impl #impl_generics ::bimetal::ContractType for #ident #type_generics #where_clause {
                type Crossing = ::bimetal::crossing::Serde;

                fn type_ref() -> ::bimetal::ir::TypeRef {
                    ::core::unreachable!("the `Model` derive failed to compile")
                }
            }
        }
    })
}

/// Expand a valid `Model` derive.
fn expand(input: &DeriveInput) -> syn::Result<TokenStream2> {
    use syn::ext::IdentExt;

    types::reject_generics(&input.generics, input.ident.span())?;
    let ident = &input.ident;
    let type_name = ident.unraw().to_string();
    let docs = attributes::docs_tokens(&input.attrs);
    let id = quote!(concat!(module_path!(), "::", #type_name));
    attributes::reject_type_attributes(&input.attrs)?;
    // The registration renders the field types outside the type's `impl`,
    // where `Self` names nothing, so a recursive type names itself.
    let mut data = input.data.clone();
    types::SelfToPath(&ident.clone().into()).visit_data_mut(&mut data);
    let ModelShape { shape, check } = match &data {
        Data::Struct(data) => struct_shape(&input.attrs, ident, data)?,
        Data::Enum(data) => enum_shape(&input.attrs, data)?,
        Data::Union(data) => {
            return Err(syn::Error::new(
                data.union_token.span,
                "unions cannot cross a Bimetal boundary",
            ));
        }
    };
    let check_rules = check.map(|check| {
        quote! {
            const HAS_RULES: bool = true;

            fn check_rules(
                &self,
            ) -> ::core::result::Result<(), ::bimetal::runtime::ValueError> {
                #check
                ::core::result::Result::Ok(())
            }
        }
    });

    let registration = registration::submit_type(&type_name, &id, &id, &docs, &shape);
    Ok(quote! {
        impl ::bimetal::ContractType for #ident {
            const NEEDS_PLAN: bool = true;

            type Crossing = ::bimetal::crossing::Serde;

            #[cold]
            fn type_ref() -> ::bimetal::ir::TypeRef {
                ::bimetal::__private::named_type_ref(env!("CARGO_PKG_NAME"), #id)
            }

            #check_rules
        }

        #registration
    })
}

/// Analyze one supported struct shape and render its contract
/// representation and its rule check.
fn struct_shape(attrs: &[Attribute], ident: &Ident, data: &DataStruct) -> syn::Result<ModelShape> {
    let serde = attributes::serde_container(attrs)?;
    if serde.rename_all_fields.is_some() {
        return Err(syn::Error::new(
            ident.span(),
            "`#[serde(rename_all_fields = ...)]` is supported only on enums",
        ));
    }
    if serde.tag.is_some() {
        // Serde would add a field with the struct's name, which the hosts
        // would not declare.
        return Err(syn::Error::new(
            ident.span(),
            "`#[serde(tag = ...)]` is supported only on enums; remove it, or declare the tag as a field",
        ));
    }
    match &data.fields {
        Fields::Named(fields) => {
            if serde.transparent {
                return Err(syn::Error::new(
                    ident.span(),
                    "a transparent struct must have exactly one tuple field",
                ));
            }
            let fields = model_fields(fields, serde.rename_all, None)?;
            let needs_check = fields.iter().any(|field| !field.is_rule_free());
            let check = needs_check.then(|| {
                let checks = fields.iter().map(|field| {
                    let ident = &field.ident;
                    field.check(&quote!(&self.#ident))
                });
                quote!(#(#checks)*)
            });
            let shape = if let Some(specs) = all_simple_specs(&fields) {
                quote!(::bimetal::registry::simple_struct(&[#(#specs),*]))
            } else {
                let definitions = fields.iter().map(|field| &field.definition);
                quote!(::bimetal::ir::TypeShape::Struct {
                    fields: vec![#(#definitions),*],
                })
            };
            Ok(ModelShape { shape, check })
        }
        Fields::Unnamed(fields) if fields.unnamed.len() == 1 && serde.transparent => {
            let field = fields
                .unnamed
                .first()
                .expect("the match guard checked for exactly one field");
            let options = FieldOptions::parse(&field.attrs)?;
            options.validate_alias(field)?;
            let boundary = options
                .boundary
                .or_else(|| types::bytes_boundary(&field.ty));
            let target = types::type_ref_tokens(&field.ty, boundary)?;
            let ty = &field.ty;
            let needs_check = boundary.is_none() && !types::is_known_rule_free(ty);
            Ok(ModelShape {
                shape: quote!(::bimetal::ir::TypeShape::Alias {
                    target: #target,
                }),
                // The alias is its value on the wire, so the path stays. Bytes
                // and buffers hold no models.
                check: needs_check.then(|| {
                    quote! {
                        if <#ty as ::bimetal::ContractType>::HAS_RULES {
                            ::bimetal::ContractType::check_rules(&self.0)?;
                        }
                    }
                }),
            })
        }
        Fields::Unnamed(fields) => Err(syn::Error::new(
            fields.span(),
            "tuple structs require `#[serde(transparent)]` and exactly one field",
        )),
        Fields::Unit => Err(syn::Error::new(
            ident.span(),
            "unit structs are not Bimetal contract types",
        )),
    }
}

/// Analyze an enum and render its variants and its rule check. Without
/// `#[serde(tag = ...)]`, an enum of unit variants is a string enum, and one
/// with a variant that carries data is externally tagged, Serde's default.
fn enum_shape(attrs: &[Attribute], data: &DataEnum) -> syn::Result<ModelShape> {
    let serde = attributes::serde_container(attrs)?;
    let carries_data = data
        .variants
        .iter()
        .any(|variant| !matches!(variant.fields, Fields::Unit));
    if serde.tag.is_none() && carries_data {
        return external_enum_shape(&serde, data);
    }
    let variants: Vec<ModelVariant> = data
        .variants
        .iter()
        .map(|variant| variant_tokens(variant, &serde))
        .collect::<syn::Result<_>>()?;
    let Some(tag) = serde.tag else {
        let specs = variants.iter().map(|variant| {
            variant
                .unit_spec
                .as_ref()
                .expect("string enum variants are all unit")
        });
        return Ok(ModelShape {
            shape: quote!(::bimetal::registry::string_enum(&[#(#specs),*])),
            check: None,
        });
    };
    let definitions = variants.iter().map(|variant| &variant.definition);
    // An enum without variants or with only rule-free variants skips checking.
    let check = variants.iter().any(|variant| variant.needs_check).then(|| {
        let arms = variants.iter().map(|variant| &variant.check_arm);
        quote! {
            match self {
                #(#arms)*
            }
        }
    });
    Ok(ModelShape {
        shape: quote!(::bimetal::registry::tagged_enum(
            #tag,
            vec![#(#definitions),*],
        )),
        check,
    })
}

/// One enum variant, rendered for the contract and as the arm of the enum's
/// rule check.
struct ModelVariant {
    /// The construction of the variant's `bimetal::ir::EnumVariantDef`.
    definition: TokenStream2,
    /// Static `bimetal::registry::UnitVariantSpec` initializer for unit
    /// variants.
    unit_spec: Option<TokenStream2>,
    /// The `match` arm that checks the variant's fields.
    check_arm: TokenStream2,
    /// Whether this variant can hold any rule.
    needs_check: bool,
}

/// Render one enum variant. Only an internally tagged enum, whose tag field
/// says which variant a value is, may have variants with fields.
fn variant_tokens(variant: &Variant, serde: &SerdeContainer) -> syn::Result<ModelVariant> {
    use syn::ext::IdentExt;

    reject_variant_rules(variant)?;
    let rust_name = variant.ident.unraw().to_string();
    let wire_name = attributes::serde_rename(&variant.attrs)?
        .unwrap_or_else(|| attributes::apply_serde_variant_case(&rust_name, serde.rename_all));
    let docs = attributes::docs_tokens(&variant.attrs);
    let ident = &variant.ident;
    let (fields, check_arm, needs_check) = match &variant.fields {
        Fields::Unit => (Vec::new(), quote!(Self::#ident => {}), false),
        Fields::Named(fields) if serde.tag.is_some() => {
            let fields = model_fields(fields, serde.rename_all_fields, Some(&rust_name))?;
            let needs_check = fields.iter().any(|field| !field.is_rule_free());
            let check_arm = if needs_check {
                let (bindings, pattern) = types::field_bindings(&fields);
                let checks = fields
                    .iter()
                    .zip(&bindings)
                    .map(|(field, binding)| field.check(&quote!(#binding)));
                quote!(Self::#ident #pattern => { #(#checks)* })
            } else {
                quote!(Self::#ident { .. } => {})
            };
            (fields, check_arm, needs_check)
        }
        other => {
            return Err(syn::Error::new(
                other.span(),
                "an internally tagged enum supports unit and named variants",
            ));
        }
    };
    let (definition, unit_spec) = if fields.is_empty() {
        let unit_spec = quote!(::bimetal::registry::UnitVariantSpec {
            rust_name: #rust_name,
            wire_name: #wire_name,
            docs: #docs,
        });
        let definition = quote!(::bimetal::registry::unit_variant_def(
            #rust_name,
            #wire_name,
            #docs,
        ));
        (definition, Some(unit_spec))
    } else {
        let field_vec = render_field_vec(&fields);
        let definition = quote!(::bimetal::registry::enum_variant_def(
            #rust_name,
            #wire_name,
            #docs,
            #field_vec,
        ));
        (definition, None)
    };
    Ok(ModelVariant {
        definition,
        unit_spec,
        check_arm,
        needs_check,
    })
}

/// Analyze an externally tagged enum and render its variants and its rule
/// check.
fn external_enum_shape(serde: &SerdeContainer, data: &DataEnum) -> syn::Result<ModelShape> {
    let variants: Vec<ModelVariant> = data
        .variants
        .iter()
        .map(|variant| external_variant_tokens(variant, serde))
        .collect::<syn::Result<_>>()?;
    let definitions = variants.iter().map(|variant| &variant.definition);
    let check = variants.iter().any(|variant| variant.needs_check).then(|| {
        let arms = variants.iter().map(|variant| &variant.check_arm);
        quote! {
            match self {
                #(#arms)*
            }
        }
    });
    Ok(ModelShape {
        shape: quote!(::bimetal::ir::TypeShape::ExternalEnum {
            variants: vec![#(#definitions),*],
        }),
        check,
    })
}

/// Render one variant of an externally tagged enum: a unit variant, a tuple
/// variant of one value, or a struct variant. A problem inside its data is
/// placed under the variant's wire name, the key the data crosses under.
fn external_variant_tokens(variant: &Variant, serde: &SerdeContainer) -> syn::Result<ModelVariant> {
    use syn::ext::IdentExt;

    reject_variant_rules(variant)?;
    let rust_name = variant.ident.unraw().to_string();
    let wire_name = attributes::serde_rename(&variant.attrs)?
        .unwrap_or_else(|| attributes::apply_serde_variant_case(&rust_name, serde.rename_all));
    let docs = attributes::docs_tokens(&variant.attrs);
    let ident = &variant.ident;
    let (payload, check_arm, needs_check) = match &variant.fields {
        Fields::Unit => (
            quote!(::bimetal::ir::VariantPayload::Unit),
            quote!(Self::#ident => {}),
            false,
        ),
        Fields::Unnamed(fields) if fields.unnamed.len() == 1 => {
            let field = fields
                .unnamed
                .first()
                .expect("the match guard checked for exactly one field");
            if let Some(attr) = field
                .attrs
                .iter()
                .find(|attr| attr.path().is_ident("bimetal") || attr.path().is_ident("serde"))
            {
                return Err(syn::Error::new_spanned(
                    attr,
                    "the value of a one-field variant takes no `#[bimetal(...)]` or `#[serde(...)]` attribute; put rules on the fields of its type",
                ));
            }
            let ty = types::type_ref_tokens(&field.ty, None)?;
            let inner = &field.ty;
            let needs_check = !types::is_known_rule_free(inner);
            let check_arm = if needs_check {
                quote! {
                    Self::#ident(__bimetal_value) => {
                        if <#inner as ::bimetal::ContractType>::HAS_RULES {
                            ::bimetal::ContractType::check_rules(__bimetal_value)
                                .map_err(|violation| violation.in_field(#wire_name))?;
                        }
                    }
                }
            } else {
                quote!(Self::#ident(_) => {})
            };
            (
                quote!(::bimetal::ir::VariantPayload::Value { ty: #ty }),
                check_arm,
                needs_check,
            )
        }
        Fields::Unnamed(fields) => {
            return Err(syn::Error::new(
                fields.span(),
                "a tuple variant crosses only with exactly one field; name the fields of a variant that holds more",
            ));
        }
        Fields::Named(fields) => {
            let fields = model_fields(fields, serde.rename_all_fields, Some(&rust_name))?;
            let needs_check = fields.iter().any(|field| !field.is_rule_free());
            let field_vec = render_field_vec(&fields);
            let check_arm = if needs_check {
                let (bindings, pattern) = types::field_bindings(&fields);
                let checks = fields
                    .iter()
                    .zip(&bindings)
                    .map(|(field, binding)| field.check(&quote!(#binding)));
                quote! {
                    Self::#ident #pattern => {
                        let __bimetal_check =
                            || -> ::core::result::Result<(), ::bimetal::runtime::ValueError> {
                                #(#checks)*
                                ::core::result::Result::Ok(())
                            };
                        __bimetal_check().map_err(|violation| violation.in_field(#wire_name))?;
                    }
                }
            } else {
                quote!(Self::#ident { .. } => {})
            };
            (
                quote!(::bimetal::ir::VariantPayload::Fields {
                    fields: #field_vec,
                }),
                check_arm,
                needs_check,
            )
        }
    };
    Ok(ModelVariant {
        definition: quote!(::bimetal::registry::external_variant_def(
            #rust_name,
            #wire_name,
            #docs,
            #payload,
        )),
        unit_spec: None,
        check_arm,
        needs_check,
    })
}

/// Return static `SimpleFieldSpec` tokens when every field in `fields` is
/// unconstrained and default-free.
fn all_simple_specs(fields: &[ModelField]) -> Option<Vec<&TokenStream2>> {
    fields
        .iter()
        .map(|field| field.simple_spec.as_ref())
        .collect()
}

/// Render a `Vec<FieldDef>` expression, using a compact static slice when all
/// fields are simple.
fn render_field_vec(fields: &[ModelField]) -> TokenStream2 {
    if let Some(specs) = all_simple_specs(fields) {
        quote!(::bimetal::registry::simple_fields(&[#(#specs),*]))
    } else {
        let definitions = fields.iter().map(|field| &field.definition);
        quote!(vec![#(#definitions),*])
    }
}

/// Refuse `#[bimetal(...)]` on a variant, where the derive would read no rule.
fn reject_variant_rules(variant: &Variant) -> syn::Result<()> {
    match variant
        .attrs
        .iter()
        .find(|attr| attr.path().is_ident("bimetal"))
    {
        Some(attr) => Err(syn::Error::new_spanned(
            attr,
            "an enum variant takes no `#[bimetal(...)]` attribute; put rules on the fields of its data",
        )),
        None => Ok(()),
    }
}

/// Render the contract fields of a struct, or of the variant `variant`, in
/// declaration order, leaving out the runtime-only fields that both Serde
/// and Bimetal skip.
fn model_fields(
    fields: &FieldsNamed,
    rename_all: Option<SerdeRenameRule>,
    variant: Option<&str>,
) -> syn::Result<Vec<ModelField>> {
    let mut model_fields = Vec::new();
    for field in &fields.named {
        model_fields.extend(types::field_tokens(field, rename_all, variant)?);
    }
    Ok(model_fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand_str(source: &str) -> String {
        let input: DeriveInput = syn::parse_str(source).expect("parse derive input");
        expand(&input).expect("expand model").to_string()
    }

    #[test]
    fn simple_struct_uses_static_table_and_skips_rule_checks() {
        let expanded = expand_str(
            r#"
            struct Point {
                x: f64,
                y: f64,
                label: Option<String>,
            }
            "#,
        );
        assert!(
            expanded.contains("simple_struct"),
            "expected static simple_struct table:\n{expanded}"
        );
        assert!(
            !expanded.contains("fn check_rules"),
            "rule-free struct should inherit default check_rules:\n{expanded}"
        );
    }

    #[test]
    fn constrained_struct_emits_non_inline_check_rules() {
        let expanded = expand_str(
            r#"
            struct Account {
                #[bimetal(min_length = 1)]
                name: String,
                balance: i64,
            }
            "#,
        );
        assert!(
            expanded.contains("fn check_rules"),
            "expected check_rules for constrained struct:\n{expanded}"
        );
        assert!(
            !expanded.contains("# [inline]"),
            "generated check_rules must not carry #[inline]:\n{expanded}"
        );
    }

    #[test]
    fn string_enum_uses_static_unit_variant_table() {
        let expanded = expand_str(
            r#"
            #[serde(rename_all = "snake_case")]
            enum Status {
                Pending,
                Completed,
            }
            "#,
        );
        assert!(
            expanded.contains("string_enum") && expanded.contains("UnitVariantSpec"),
            "expected static string_enum table:\n{expanded}"
        );
        assert!(
            !expanded.contains("fn check_rules"),
            "string enum should inherit default check_rules:\n{expanded}"
        );
    }
}
