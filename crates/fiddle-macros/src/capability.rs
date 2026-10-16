use proc_macro2::{TokenStream as TokenStream2, TokenTree};
use quote::{quote, quote_spanned};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Attribute, DeriveInput, Ident, LitInt, LitStr, Token, Type};

const KEYS: &str = "`id`, `version`, `input` and `output`";

enum Value {
    Id(LitStr),
    Version(LitInt),
    Input(Type),
    Output(Type),
    Absent,
    Unknown,
}

struct Arg {
    key: Ident,
    value: Value,
}

impl Parse for Arg {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let key: Ident = input.parse()?;
        let known = matches!(
            key.to_string().as_str(),
            "id" | "version" | "input" | "output"
        );
        if !input.peek(Token![=]) {
            skip_value(input)?;
            let value = match known {
                true => Value::Absent,
                false => Value::Unknown,
            };
            return Ok(Arg { key, value });
        }
        input.parse::<Token![=]>()?;
        let value = match key.to_string().as_str() {
            "id" => Value::Id(input.parse()?),
            "version" => Value::Version(input.parse()?),
            "input" => Value::Input(input.parse()?),
            "output" => Value::Output(input.parse()?),
            _ => {
                skip_value(input)?;
                Value::Unknown
            }
        };
        if !input.is_empty() && !input.peek(Token![,]) {
            return Err(syn::Error::new(
                input.span(),
                format!("`{key}` takes one value; put `,` before the next key"),
            ));
        }
        Ok(Arg { key, value })
    }
}

fn skip_value(input: ParseStream) -> syn::Result<()> {
    let mut depth = 0usize;
    while !input.is_empty() && (depth > 0 || !input.peek(Token![,])) {
        match input.parse::<TokenTree>()? {
            TokenTree::Punct(punct) if punct.as_char() == '<' => depth += 1,
            TokenTree::Punct(punct) if punct.as_char() == '>' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(())
}

struct Declaration {
    id: LitStr,
    version: u32,
    input: Type,
    output: Type,
}

pub fn expand(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let capability = &input.ident;
    let declaration = declaration(capability, &input.attrs)?;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();

    let Declaration {
        id,
        version,
        input: input_type,
        output: output_type,
    } = &declaration;
    let compose = quote_spanned! {input_type.span()=>
        Self::compose(self, input)
    };
    let declared = quote_spanned! {capability.span()=>
        ::fiddle_runtime::derive_support::compose_must_be_an_inherent_fn_of_the_capability(&(
                Self::compose,
                <Self as ::fiddle_runtime::factory::registry::CapabilityDefinition>::compose,
            ));
    };
    let requirements = quote_spanned! {id.span()=>
        Self::requirements()
    };

    Ok(quote! {
        impl #impl_generics ::fiddle_runtime::factory::registry::CapabilityDefinition
            for #capability #type_generics #where_clause
        {
            type Input = #input_type;

            type Output = #output_type;

            fn compose(
                &self,
                input: Self::Input,
            ) -> ::std::result::Result<
                ::fiddle_runtime::factory::plan::Plan<Self::Output>,
                ::fiddle_runtime::factory::plan::PlanError,
            > {
                #declared
                #compose
            }

            fn descriptor() -> ::fiddle_runtime::factory::registry::CapabilityDescriptor {
                ::fiddle_runtime::factory::registry::CapabilityDescriptor::of::<Self>(
                    ::fiddle_runtime::core::CapabilityId(#id),
                    #version,
                    #requirements,
                )
            }
        }
    })
}

fn declaration(capability: &Ident, attrs: &[Attribute]) -> syn::Result<Declaration> {
    let mut declared = attrs
        .iter()
        .filter(|attr| attr.path().is_ident("capability"));
    let attr = declared.next().ok_or_else(|| {
        syn::Error::new_spanned(
            capability,
            format!("`{capability}` derives Capability and carries no `#[capability(...)]`"),
        )
    })?;
    if let Some(second) = declared.next() {
        return Err(syn::Error::new_spanned(
            second,
            format!(
                "`{capability}` carries `#[capability(...)]` twice; \
                 declare {KEYS} once, in one attribute"
            ),
        ));
    }

    let args = attr.parse_args_with(Punctuated::<Arg, Token![,]>::parse_terminated)?;

    let mut id = None;
    let mut version = None;
    let mut input = None;
    let mut output = None;

    for Arg { key, value } in args {
        match value {
            Value::Id(value) => once(capability, &key, &mut id, value)?,
            Value::Version(value) => once(capability, &key, &mut version, value)?,
            Value::Input(value) => once(capability, &key, &mut input, value)?,
            Value::Output(value) => once(capability, &key, &mut output, value)?,
            Value::Absent => {
                return Err(syn::Error::new_spanned(
                    &key,
                    format!(
                        "`{capability}`: `#[capability(...)]` states `{key}` without a value; \
                         write `{key} = ...`"
                    ),
                ))
            }
            Value::Unknown => {
                return Err(syn::Error::new_spanned(
                    &key,
                    format!(
                        "`{capability}`: `#[capability(...)]` knows no key `{key}`; \
                         it reads {KEYS}"
                    ),
                ))
            }
        }
    }

    let id = required(capability, attr, id, "id")?;
    if id.value().is_empty() {
        return Err(syn::Error::new(
            id.span(),
            format!("`{capability}`: `id` is empty; a capability states a stable id"),
        ));
    }
    let version = required(capability, attr, version, "version")?;
    let version = version.base10_parse::<u32>().map_err(|_| {
        syn::Error::new(
            version.span(),
            format!(
                "`{capability}`: `version` reads `{version}`; \
                 a revision is an unsigned 32-bit integer"
            ),
        )
    })?;

    Ok(Declaration {
        id,
        version,
        input: required(capability, attr, input, "input")?,
        output: required(capability, attr, output, "output")?,
    })
}

fn once<T>(capability: &Ident, key: &Ident, held: &mut Option<T>, value: T) -> syn::Result<()> {
    match held.replace(value) {
        None => Ok(()),
        Some(_) => Err(syn::Error::new(
            key.span(),
            format!("`{capability}`: `#[capability(...)]` states `{key}` twice; state it once"),
        )),
    }
}

fn required<T>(capability: &Ident, attr: &Attribute, held: Option<T>, key: &str) -> syn::Result<T> {
    held.ok_or_else(|| {
        syn::Error::new_spanned(
            attr,
            format!("`{capability}`: `#[capability(...)]` states no `{key}`; it requires {KEYS}"),
        )
    })
}
