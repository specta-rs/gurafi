//! `#[derive(Input)]` and its args-only alias `#[derive(Args)]`.

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Fields, LitStr, Path, Type};

use crate::{
    attr::{deprecation_reason, parse_field_attrs},
    util::{validate_graphql_name, validate_type_name},
};

struct InputField {
    ident: syn::Ident,
    ty: Type,
    graphql_name: LitStr,
    description: Option<LitStr>,
    default: TokenStream,
    missing: TokenStream,
    deprecation: Option<LitStr>,
    validate: Option<Path>,
}

/// Whether `ty` is spelled `Option<...>` (possibly through a full path).
fn is_option(ty: &Type) -> bool {
    let Type::Path(path) = ty else {
        return false;
    };
    path.path
        .segments
        .last()
        .is_some_and(|segment| segment.ident == "Option")
}

pub fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "`#[derive(Input)]` does not support generic types; an input object's fields must \
             have concrete GraphQL types",
        ));
    }
    let ident = &input.ident;
    let fields = match &input.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(named) => named,
            Fields::Unnamed(_) => {
                return Err(syn::Error::new_spanned(
                    &data.fields,
                    "`#[derive(Input)]` requires a struct with named fields; a tuple struct \
                     has no field names to expose as GraphQL input fields",
                ));
            }
            Fields::Unit => {
                return Err(syn::Error::new_spanned(
                    &input.ident,
                    "`#[derive(Input)]` cannot be used on a unit struct; use `gurafi::NoArgs` \
                     when a field takes no arguments",
                ));
            }
        },
        Data::Enum(_) => {
            return Err(syn::Error::new_spanned(
                &input.ident,
                "`#[derive(Input)]` can only be used on structs; use `#[derive(Enum)]` for an \
                 enum input type",
            ));
        }
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                &input.ident,
                "`#[derive(Input)]` can only be used on structs",
            ));
        }
    };

    let attrs = crate::attr::parse_type_attrs(&input.attrs)?;
    let graphql_type_name = attrs
        .name
        .as_ref()
        .map_or_else(|| ident.to_string(), LitStr::value);
    // Without an explicit name the type is args-only: its fields become a field's arguments, but
    // no named input object is registered. This is the difference between
    // `#[derive(Input)] struct FriendsArgs` (arguments) and
    // `#[derive(Input)] #[graphql(name = "FilterInput")] struct Filter` (a reusable input).
    let type_name = match &attrs.name {
        Some(name) => quote!(::core::option::Option::Some(#name)),
        None => quote!(::core::option::Option::None),
    };
    if let Some(name) = &attrs.name {
        validate_type_name(&graphql_type_name, name.span())?;
    }
    if attrs.one_of && attrs.name.is_none() {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "`#[graphql(one_of)]` requires a GraphQL name: add \
             `#[graphql(name = \"...\")]` so the `@oneOf` input object exists in the schema",
        ));
    }

    let mut parsed = Vec::new();
    for field in &fields.named {
        let Some(field_ident) = field.ident.clone() else {
            return Err(syn::Error::new_spanned(field, "expected a named field"));
        };
        let field_attrs = parse_field_attrs(&field.attrs)?;
        let graphql_name = field_attrs
            .name
            .clone()
            .unwrap_or_else(|| LitStr::new(&field_ident.to_string(), field_ident.span()));
        validate_graphql_name(&graphql_name.value(), graphql_name.span())?;
        if field_attrs.default.is_some() && field_attrs.default_with.is_some() {
            return Err(syn::Error::new_spanned(
                &field_ident,
                "an input field can have `default` or `default_with`, not both",
            ));
        }
        if attrs.one_of {
            if !is_option(&field.ty) {
                return Err(syn::Error::new_spanned(
                    &field.ty,
                    "every field of a `#[graphql(one_of)]` input must be `Option<T>`: the \
                     specification requires one-of fields to be nullable",
                ));
            }
            if field_attrs.default.is_some() || field_attrs.default_with.is_some() {
                return Err(syn::Error::new_spanned(
                    &field_ident,
                    "a `#[graphql(one_of)]` input field must not have a default value",
                ));
            }
        }

        let ty = field.ty.clone();
        let field_name = graphql_name.value();

        let default = match (&field_attrs.default, &field_attrs.default_with) {
            (Some(expr), _) => quote! {
                {
                    let value: #ty = #expr;
                    let value = <#ty as ::gurafi::IntoValue>::into_value(value)
                        .map_err(|error| ::gurafi::gql::GraphQLError::new(::std::format!(
                            "Failed to serialize the default value of input field `{}.{}`: {}",
                            #graphql_type_name,
                            #field_name,
                            error.message(),
                        )))?;
                    field = field.default_value(value);
                }
            },
            (_, Some(path)) => quote! {
                {
                    let value: #ty = #path();
                    let value = <#ty as ::gurafi::IntoValue>::into_value(value)
                        .map_err(|error| ::gurafi::gql::GraphQLError::new(::std::format!(
                            "Failed to serialize the default value of input field `{}.{}`: {}",
                            #graphql_type_name,
                            #field_name,
                            error.message(),
                        )))?;
                    field = field.default_value(value);
                }
            },
            (None, None) => quote! {},
        };

        let missing = if field_attrs.default.is_some() || field_attrs.default_with.is_some() {
            let value = match (&field_attrs.default, &field_attrs.default_with) {
                (Some(expr), _) => quote!(#expr),
                (_, Some(path)) => quote!(#path()),
                (None, None) => unreachable!(),
            };
            quote! {
                {
                    let value: #ty = #value;
                    let value = <#ty as ::gurafi::IntoValue>::into_value(value)
                        .map_err(|error| ::gurafi::gql::GraphQLError::new(::std::format!(
                            "Failed to serialize the default value of input field `{}.{}`: {}",
                            #graphql_type_name,
                            #field_name,
                            error.message(),
                        )))?;
                    <#ty as ::gurafi::FromValue>::from_value(&value)
                        .map_err(|error| ::gurafi::gql::GraphQLError::new(::std::format!(
                            "Invalid value for input field `{}.{}`: {}",
                            #graphql_type_name,
                            #field_name,
                            error.message(),
                        )))?
                }
            }
        } else {
            quote! {
                <#ty as ::gurafi::FromValue>::from_value(&::gurafi::gql::Value::Null)
                    .map_err(|error| ::gurafi::gql::GraphQLError::new(::std::format!(
                        "Invalid value for input field `{}.{}`: {}",
                        #graphql_type_name,
                        #field_name,
                        error.message(),
                    )))?
            }
        };

        parsed.push(InputField {
            ident: field_ident,
            ty,
            graphql_name,
            description: field_attrs.description,
            default,
            missing,
            deprecation: deprecation_reason(&field_attrs.deprecated),
            validate: field_attrs.validate,
        });
    }

    let type_description = match &attrs.description {
        Some(description) => quote!(Some(#description)),
        None => quote!(None),
    };

    let field_docs = parsed.iter().map(|field| {
        let description = match &field.description {
            Some(description) => quote!(field = field.description(#description);),
            None => quote!(),
        };
        let deprecation = match &field.deprecation {
            Some(reason) => quote!(field = field.deprecation_reason(#reason);),
            None => quote!(),
        };
        quote! {
            #description
            #deprecation
        }
    });
    let field_definitions = parsed.iter().zip(field_docs).map(|(field, docs)| {
        let name = &field.graphql_name;
        let ty = &field.ty;
        let default = &field.default;
        quote! {
            {
                let mut field = ::gurafi::gql::InputValue::new(
                    #name,
                    <#ty as ::gurafi::InputType>::input_type(),
                );
                #docs
                #default
                fields.push(field);
            }
        }
    });

    let constructor_fields = parsed.iter().map(|field| {
        let ident = &field.ident;
        let name = &field.graphql_name;
        let ty = &field.ty;
        let missing = &field.missing;
        quote! {
            #ident: match input.get(#name) {
                Some(value) => <#ty as ::gurafi::FromValue>::from_value(value)
                    .map_err(|error| ::gurafi::gql::GraphQLError::new(::std::format!(
                        "Invalid value for input field `{}.{}`: {}",
                        #graphql_type_name,
                        #name,
                        error.message(),
                    )))?,
                None => #missing,
            },
        }
    });

    let field_values = parsed.iter().map(|field| {
        let ident = &field.ident;
        let name = &field.graphql_name;
        quote! {
            object.insert(
                ::gurafi::gql::Name::from(#name),
                ::gurafi::IntoValue::into_value(self.#ident)?,
            );
        }
    });

    let field_validations = parsed.iter().filter_map(|field| {
        let path = field.validate.as_ref()?;
        let ident = &field.ident;
        let name = &field.graphql_name;
        Some(quote! {
            #path(&self.#ident).map_err(|error| ::gurafi::gql::GraphQLError::new(
                ::std::format!(
                    "Invalid value for input field `{}.{}`: {}",
                    #graphql_type_name,
                    #name,
                    error.message(),
                ),
            ))?;
        })
    });
    let one_of_from_object_validation = if attrs.one_of {
        quote! {
            if input.len() != 1 {
                return ::core::result::Result::Err(::gurafi::gql::GraphQLError::new(
                    ::std::format!(
                        "OneOf input object \"{}\" must specify exactly one non-null field, \
                         but {} were selected.",
                        #graphql_type_name,
                        input.len(),
                    ),
                ));
            }
            if input
                .values()
                .next()
                .is_some_and(::gurafi::gql::Value::is_null)
            {
                return ::core::result::Result::Err(::gurafi::gql::GraphQLError::new(
                    ::std::format!(
                        "OneOf input object \"{}\" must specify exactly one non-null field, \
                         but the selected field was null.",
                        #graphql_type_name,
                    ),
                ));
            }
        }
    } else {
        quote! {}
    };
    let one_of_validation = if attrs.one_of {
        let field_idents = parsed.iter().map(|field| &field.ident);
        quote! {
            let mut selected = 0usize;
            #(
                if ::core::option::Option::is_some(&self.#field_idents) {
                    selected += 1;
                }
            )*
            if selected != 1 {
                return ::core::result::Result::Err(::gurafi::gql::GraphQLError::new(
                    ::std::format!(
                        "OneOf input object \"{}\" must specify exactly one non-null field, \
                         but {} were selected.",
                        #graphql_type_name,
                        selected,
                    ),
                ));
            }
        }
    } else {
        quote! {}
    };
    let type_validation = attrs.validate.as_ref().map(|path| {
        quote! {
            #path(self).map_err(|error| ::gurafi::gql::GraphQLError::new(::std::format!(
                "Invalid value for input type `{}`: {}",
                #graphql_type_name,
                error.message(),
            )))?;
        }
    });

    let nested_registrations: Vec<_> = parsed
        .iter()
        .map(|field| {
            let ty = &field.ty;
            quote! {
                <#ty as ::gurafi::InputType>::register_input(registry);
            }
        })
        .collect();

    let one_of = attrs.one_of;

    Ok(quote! {
        const _: () = {
            #[automatically_derived]
            impl ::gurafi::InputObject for #ident {
                const NAME: ::core::option::Option<&'static str> = #type_name;

                fn description() -> ::core::option::Option<&'static str> {
                    #type_description
                }

                fn one_of() -> bool {
                    #one_of
                }

                fn fields() -> ::core::result::Result<
                    ::std::vec::Vec<::gurafi::gql::InputValue>,
                    ::gurafi::gql::GraphQLError,
                > {
                    let mut fields = ::std::vec::Vec::new();
                    #(#field_definitions)*
                    ::core::result::Result::Ok(fields)
                }

                fn from_object(
                    input: &::gurafi::gql::Object,
                ) -> ::core::result::Result<
                    Self,
                    ::gurafi::gql::GraphQLError,
                > {
                    #one_of_from_object_validation
                    ::core::result::Result::Ok(Self {
                        #(#constructor_fields)*
                    })
                }

                fn validate(&self) -> ::core::result::Result<(), ::gurafi::gql::GraphQLError> {
                    #one_of_validation
                    #(#field_validations)*
                    #type_validation
                    ::core::result::Result::Ok(())
                }

                fn register_args(registry: &mut ::gurafi::TypeRegistry) {
                    if <Self as ::gurafi::InputObject>::NAME.is_some() {
                        registry.register_input_object::<Self>();
                    } else {
                        <Self as ::gurafi::InputObject>::register_input_fields(registry);
                    }
                }

                fn register_input_fields(registry: &mut ::gurafi::TypeRegistry) {
                    #(#nested_registrations)*
                }
            }

            #[automatically_derived]
            impl ::gurafi::InputType for #ident {
                fn input_type() -> ::gurafi::gql::TypeRef {
                    match <Self as ::gurafi::InputObject>::NAME {
                        ::core::option::Option::Some(name) => {
                            ::gurafi::gql::TypeRef::named(name).non_null()
                        }
                        // Reaching this in a schema is reported as a build error by
                        // `TypeRegistry::unnamed_input`; the placeholder only keeps the type
                        // well-formed so the actionable error is the one the user sees.
                        ::core::option::Option::None => {
                            ::gurafi::gql::TypeRef::named("__GurafiUnnamedInput")
                        }
                    }
                }

                fn register_input(registry: &mut ::gurafi::TypeRegistry) {
                    if <Self as ::gurafi::InputObject>::NAME.is_some() {
                        registry.register_input_object::<Self>();
                    } else {
                        registry.unnamed_input::<Self>();
                    }
                }
            }

            #[automatically_derived]
            impl ::gurafi::IntoValue for #ident {
                fn into_value(
                    self,
                ) -> ::core::result::Result<
                    ::gurafi::gql::Value,
                    ::gurafi::gql::GraphQLError,
                > {
                    let mut object = ::gurafi::gql::Object::new();
                    #(#field_values)*
                    ::core::result::Result::Ok(
                        ::gurafi::gql::Value::Object(::std::sync::Arc::new(object)),
                    )
                }
            }

            #[automatically_derived]
            impl ::gurafi::FromValue for #ident {
                fn from_value(
                    value: &::gurafi::gql::Value,
                ) -> ::core::result::Result<
                    Self,
                    ::gurafi::gql::GraphQLError,
                > {
                    match value {
                        ::gurafi::gql::Value::Object(object) => {
                            let value = <Self as ::gurafi::InputObject>::from_object(object)?;
                            <Self as ::gurafi::InputObject>::validate(&value)?;
                            ::core::result::Result::Ok(value)
                        }
                        other => ::core::result::Result::Err(
                            ::gurafi::gql::GraphQLError::new(::std::format!(
                                "Expected an object for input type `{}` but found {}.",
                                #graphql_type_name,
                                other.kind(),
                            )),
                        ),
                    }
                }
            }
        };
    })
}
