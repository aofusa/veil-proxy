//! `#[derive(WireKnown)]`: the table of field numbers a prost type knows (used inside veil only).
//!
//! It reads the same `#[prost(...)]` attributes that prost decodes with, so the table cannot drift
//! from the type. `#[wire(...)]` says what to do with the numbers the type does not define.

// F-431。出す表の型と、表を使う走査は本体の `src/mesh/wire.rs`。

use crate::util::{first_generic, last_ident, strip};
use proc_macro2::{Span, TokenStream};
use quote::{quote, ToTokens};
use std::collections::{BTreeMap, BTreeSet};
use syn::{
    ext::IdentExt, parenthesized, parse::ParseStream, punctuated::Punctuated, spanned::Spanned,
    Attribute, Data, DataEnum, DataStruct, DeriveInput, Error, Expr, ExprRange, Fields,
    GenericArgument, Ident, Lit, LitInt, LitStr, PathArguments, RangeLimits, Result, Token, Type,
};

/// The largest field number protobuf allows.
const MAX_TAG: u32 = (1 << 29) - 1;

pub fn expand(item: TokenStream) -> Result<TokenStream> {
    let input: DeriveInput = syn::parse2(item)?;
    if !input.generics.params.is_empty() {
        return Err(Error::new(
            input.generics.span(),
            "WireKnown does not support generic types",
        ));
    }
    match &input.data {
        Data::Struct(s) => message(&input, s),
        Data::Enum(e) => oneof(&input, e),
        Data::Union(_) => Err(Error::new(
            input.ident.span(),
            "WireKnown supports prost messages (structs) and oneofs (enums)",
        )),
    }
}

/// What the `#[prost(...)]` attribute of a field or a oneof variant says.
enum Shape {
    Scalar,
    /// `int32` or `enumeration`: `#[wire(values(...))]` is required
    Int32,
    Message,
    /// A map; `true` if the value is a message
    Map(bool),
    Oneof,
}

struct Prost {
    shape: Shape,
    tags: Vec<u32>,
    repeated: bool,
}

fn prost_attr(attrs: &[Attribute], at: Span) -> Result<Prost> {
    let mut shape = None;
    let mut tags = Vec::new();
    let mut repeated = false;
    for a in attrs.iter().filter(|a| a.path().is_ident("prost")) {
        a.parse_nested_meta(|meta| {
            let key = meta
                .path
                .get_ident()
                .map(|i| i.unraw().to_string())
                .unwrap_or_default();
            let value = if meta.input.peek(Token![=]) {
                Some(meta.value()?.parse::<Lit>()?)
            } else {
                None
            };
            let found = match key.as_str() {
                "tag" | "tags" => {
                    tags.extend(tag_list(value.as_ref(), meta.path.span())?);
                    None
                }
                "repeated" => {
                    repeated = true;
                    None
                }
                "optional" | "required" | "boxed" | "packed" | "default" => None,
                "message" => Some(Shape::Message),
                "oneof" => Some(Shape::Oneof),
                "int32" | "enumeration" => Some(Shape::Int32),
                "bool" | "string" | "bytes" | "uint32" | "uint64" | "int64" | "sint32"
                | "sint64" | "fixed32" | "fixed64" | "sfixed32" | "sfixed64" | "float"
                | "double" => Some(Shape::Scalar),
                "map" | "btree_map" | "hash_map" => {
                    Some(Shape::Map(map_value(value.as_ref(), meta.path.span())?))
                }
                // 知らない語を読み飛ばすと、表に抜けができる（`group` もここ）
                _ => return Err(meta.error("WireKnown does not support this prost attribute")),
            };
            if let Some(s) = found {
                if shape.replace(s).is_some() {
                    return Err(meta.error("the field has two prost types"));
                }
            }
            Ok(())
        })?;
    }
    let Some(shape) = shape else {
        return Err(Error::new(
            at,
            "WireKnown needs a #[prost(...)] attribute with the type of the field",
        ));
    };
    if tags.is_empty() {
        return Err(Error::new(
            at,
            "WireKnown needs an explicit `tag` (or `tags` for a oneof)",
        ));
    }
    if tags.len() > 1 && !matches!(shape, Shape::Oneof) {
        return Err(Error::new(at, "only a oneof can have more than one tag"));
    }
    Ok(Prost {
        shape,
        tags,
        repeated,
    })
}

/// `tag = "5"`, `tag = 5` or `tags = "1, 2"`.
fn tag_list(value: Option<&Lit>, at: Span) -> Result<Vec<u32>> {
    match value {
        Some(Lit::Int(i)) => Ok(vec![tag_number(i.base10_parse::<u32>().ok(), i.span())?]),
        Some(Lit::Str(s)) => s
            .value()
            .split(',')
            .map(|t| tag_number(t.trim().parse::<u32>().ok(), s.span()))
            .collect(),
        _ => Err(Error::new(at, "expected a field number")),
    }
}

fn tag_number(tag: Option<u32>, at: Span) -> Result<u32> {
    tag.filter(|t| (1..=MAX_TAG).contains(t))
        .ok_or_else(|| Error::new(at, format!("a field number must be from 1 to {MAX_TAG}")))
}

/// Whether the value of `map = "string, V"` is a message.
fn map_value(value: Option<&Lit>, at: Span) -> Result<bool> {
    let Some(Lit::Str(s)) = value else {
        return Err(Error::new(at, "expected `map = \"string, <value>\"`"));
    };
    let text = s.value();
    let Some((key, value)) = text.split_once(',') else {
        return Err(Error::new(s.span(), "expected `map = \"string, <value>\"`"));
    };
    // 走査が道に書くキーは文字列だけ（メッシュの API の map はどれも文字列のキー）
    if key.trim() != "string" {
        return Err(Error::new(
            s.span(),
            "WireKnown supports only maps with string keys",
        ));
    }
    Ok(value.trim() == "message")
}

/// The message type behind `Option`, `Vec`, `Box` and the value of a map.
fn message_type(ty: &Type) -> &Type {
    let ty = strip(ty);
    let inner = match last_ident(ty).as_deref() {
        Some("Option" | "Vec" | "Box") => first_generic(ty),
        Some("HashMap" | "BTreeMap") => second_generic(ty),
        _ => None,
    };
    inner.map_or(ty, message_type)
}

fn second_generic(ty: &Type) -> Option<&Type> {
    let Type::Path(p) = ty else { return None };
    let PathArguments::AngleBracketed(args) = &p.path.segments.last()?.arguments else {
        return None;
    };
    args.args
        .iter()
        .filter_map(|a| match a {
            GenericArgument::Type(t) => Some(t),
            _ => None,
        })
        .nth(1)
}

/// `values(0..=4, 6)` on a field, with an optional `deny` or `warn` next to it, or
/// `values(any, "reason")` when the number is not checked.
#[derive(Default)]
struct FieldWire {
    values: Option<(Span, Vec<(i32, i32)>)>,
    /// Where `values(any, ...)` was written
    any: Option<Span>,
    level: Option<TokenStream>,
}

fn field_wire(attrs: &[Attribute]) -> Result<FieldWire> {
    let mut out = FieldWire::default();
    for a in attrs.iter().filter(|a| a.path().is_ident("wire")) {
        a.parse_nested_meta(|meta| {
            if meta.path.is_ident("values") {
                if out.values.is_some() || out.any.is_some() {
                    return Err(meta.error("`values` is given twice"));
                }
                let inner;
                parenthesized!(inner in meta.input);
                let ahead = inner.fork();
                if ahead.parse::<Ident>().is_ok_and(|i| i == "any") {
                    inner.parse::<Ident>()?;
                    inner.parse::<Token![,]>()?;
                    reason(&inner)?;
                    end(&inner)?;
                    out.any = Some(meta.path.span());
                    return Ok(());
                }
                let list = Punctuated::<Expr, Token![,]>::parse_terminated(&inner)?;
                let ranges = list.iter().map(value_range).collect::<Result<Vec<_>>>()?;
                if ranges.is_empty() {
                    return Err(meta.error("`values` needs at least one value"));
                }
                out.values = Some((meta.path.span(), ranges));
                return Ok(());
            }
            let level = if meta.path.is_ident("deny") {
                quote!(crate::mesh::wire::Level::Refuse)
            } else if meta.path.is_ident("warn") {
                quote!(crate::mesh::wire::Level::Warn)
            } else {
                return Err(meta.error(
                    "expected `values(...)`, `deny` or `warn` on a field (declare the numbers the \
                     type does not define on the type)",
                ));
            };
            if out.level.replace(level).is_some() {
                return Err(meta.error("the level is given twice"));
            }
            Ok(())
        })?;
        if out.values.is_none() && out.level.is_some() {
            return Err(Error::new(
                a.span(),
                "`deny` and `warn` on a field need `values(...)` first",
            ));
        }
    }
    Ok(out)
}

fn value_range(e: &Expr) -> Result<(i32, i32)> {
    let (lo, hi) = match e {
        Expr::Range(ExprRange {
            start: Some(lo),
            limits: RangeLimits::Closed(_),
            end: Some(hi),
            ..
        }) => (int(lo)?, int(hi)?),
        Expr::Range(_) => return Err(Error::new(e.span(), "write a range as `0..=4`")),
        other => {
            let v = int(other)?;
            (v, v)
        }
    };
    if lo > hi {
        return Err(Error::new(e.span(), "the range is empty"));
    }
    Ok((lo, hi))
}

fn int(e: &Expr) -> Result<i32> {
    let text = e.to_token_stream().to_string().replace(' ', "");
    text.parse()
        .map_err(|_| Error::new(e.span(), "expected an integer literal"))
}

/// One entry of the table, and the message type it leads to.
fn field_entry(name: &str, ty: &Type, attrs: &[Attribute], p: &Prost) -> Result<TokenStream> {
    let wire = field_wire(attrs)?;
    let tag = p.tags[0];
    let repeated = p.repeated;
    let next = || {
        let t = message_type(ty);
        quote!(<#t as crate::mesh::wire::WireKnown>::spec)
    };
    // An `int32` is how prost reads an enum, so a forgotten `values` would accept any number as
    // known. Every one says which values it reads, or why it does not care.
    if matches!(p.shape, Shape::Int32) && wire.values.is_none() && wire.any.is_none() {
        return Err(Error::new(
            ty.span(),
            "an int32 field needs `#[wire(values(..))]` or `#[wire(values(any, \"reason\"))]`",
        ));
    }
    if let Some(at) = wire.any.filter(|_| !matches!(p.shape, Shape::Int32)) {
        return Err(Error::new(
            at,
            "`values` needs an int32 or enumeration field",
        ));
    }
    let kind = match (&p.shape, wire.values) {
        (Shape::Int32, Some((_, ranges))) => {
            let (lo, hi): (Vec<_>, Vec<_>) = ranges.into_iter().unzip();
            let level = match wire.level {
                Some(l) => quote!(::core::option::Option::Some(#l)),
                None => quote!(::core::option::Option::None),
            };
            quote!(crate::mesh::wire::Kind::Values(&[#((#lo, #hi)),*], #level))
        }
        (_, Some((at, _))) => {
            return Err(Error::new(
                at,
                "`values` needs an int32 or enumeration field",
            ))
        }
        (Shape::Message, None) => {
            let next = next();
            quote!(crate::mesh::wire::Kind::Message(#next))
        }
        (Shape::Map(true), None) => {
            let next = next();
            quote!(crate::mesh::wire::Kind::Map(::core::option::Option::Some(#next)))
        }
        (Shape::Map(false), None) => {
            quote!(crate::mesh::wire::Kind::Map(::core::option::Option::None))
        }
        (Shape::Scalar | Shape::Int32 | Shape::Oneof, None) => {
            quote!(crate::mesh::wire::Kind::Scalar)
        }
    };
    Ok(
        quote!(crate::mesh::wire::Field { tag: #tag, name: #name, repeated: #repeated, kind: #kind }),
    )
}

/// The `#[wire(...)]` attributes of a struct.
#[derive(Default)]
struct TypeWire {
    level: Option<TokenStream>,
    opaque: bool,
    rules: BTreeMap<u32, (Span, TokenStream)>,
}

fn type_wire(input: &DeriveInput) -> Result<TypeWire> {
    let mut out = TypeWire::default();
    for a in input.attrs.iter().filter(|a| a.path().is_ident("wire")) {
        a.parse_nested_meta(|meta| {
            let word = meta
                .path
                .get_ident()
                .map(|i| i.to_string())
                .unwrap_or_default();
            // 括弧の無い `refuse`・`warn` が型の既定、括弧のある物は番号ごとの宣言
            if !meta.input.peek(syn::token::Paren) {
                let level = match word.as_str() {
                    "refuse" => quote!(crate::mesh::wire::Level::Refuse),
                    "warn" => quote!(crate::mesh::wire::Level::Warn),
                    "close" => quote!(crate::mesh::wire::Level::Close),
                    _ => {
                        return Err(meta.error(
                            "expected `refuse`, `warn`, `close`, `opaque(\"reason\")`, or: \
                             `deny(N, \"name\")`, `warn(N, \"name\")`, `close(N, \"name\")`, \
                             `ignore(N, \"name\", \"reason\")`, \
                             `ignore_default(N, \"name\", warn)`",
                        ))
                    }
                };
                if out.level.replace(level).is_some() {
                    return Err(meta.error("the default of the type is given twice"));
                }
                return Ok(());
            }
            let inner;
            parenthesized!(inner in meta.input);
            if word == "opaque" {
                reason(&inner)?;
                end(&inner)?;
                out.opaque = true;
                return Ok(());
            }
            let number: LitInt = inner.parse()?;
            let tag = tag_number(number.base10_parse().ok(), number.span())?;
            inner.parse::<Token![,]>()?;
            let name: LitStr = inner.parse()?;
            if name.value().trim().is_empty() {
                return Err(Error::new(name.span(), "the field name is empty"));
            }
            let act = match word.as_str() {
                "deny" => quote!(crate::mesh::wire::Act::Report(
                    crate::mesh::wire::Level::Refuse
                )),
                "warn" => quote!(crate::mesh::wire::Act::Report(
                    crate::mesh::wire::Level::Warn
                )),
                "close" => quote!(crate::mesh::wire::Act::Report(
                    crate::mesh::wire::Level::Close
                )),
                "ignore" => {
                    inner.parse::<Token![,]>()?;
                    reason(&inner)?;
                    quote!(crate::mesh::wire::Act::Ignore)
                }
                "ignore_default" => {
                    inner.parse::<Token![,]>()?;
                    let level: Ident = inner.parse()?;
                    match level.to_string().as_str() {
                        "deny" => quote!(crate::mesh::wire::Act::IgnoreDefault(
                            crate::mesh::wire::Level::Refuse
                        )),
                        "warn" => quote!(crate::mesh::wire::Act::IgnoreDefault(
                            crate::mesh::wire::Level::Warn
                        )),
                        _ => return Err(Error::new(level.span(), "expected `warn` or `deny`")),
                    }
                }
                _ => {
                    return Err(meta.error(
                        "expected `deny`, `warn`, `close`, `ignore`, `ignore_default` or \
                         `opaque`",
                    ))
                }
            };
            end(&inner)?;
            let rule = quote!(crate::mesh::wire::Rule { tag: #tag, name: #name, act: #act });
            if out.rules.insert(tag, (number.span(), rule)).is_some() {
                return Err(Error::new(
                    number.span(),
                    format!("field {tag} is declared twice"),
                ));
            }
            Ok(())
        })?;
    }
    Ok(out)
}

/// The reason why something is not looked at. It must not be empty.
fn reason(input: ParseStream<'_>) -> Result<()> {
    let text: LitStr = input
        .parse()
        .map_err(|e| Error::new(e.span(), "expected the reason as a string"))?;
    if text.value().trim().is_empty() {
        return Err(Error::new(text.span(), "the reason is empty"));
    }
    Ok(())
}

/// Nothing but an optional comma may follow.
fn end(input: ParseStream<'_>) -> Result<()> {
    if input.peek(Token![,]) {
        input.parse::<Token![,]>()?;
    }
    if input.is_empty() {
        Ok(())
    } else {
        Err(input.error("unexpected argument"))
    }
}

fn message(input: &DeriveInput, s: &DataStruct) -> Result<TokenStream> {
    let ident = &input.ident;
    let wire = type_wire(input)?;
    if wire.opaque && (wire.level.is_some() || !wire.rules.is_empty()) {
        return Err(Error::new(
            ident.span(),
            "an `opaque` type is not looked at, so it takes no other declaration",
        ));
    }
    let level = match (wire.level, wire.opaque) {
        (Some(l), _) => l,
        // 中を見ないので、使われない
        (None, true) => quote!(crate::mesh::wire::Level::Warn),
        (None, false) => {
            return Err(Error::new(
                ident.span(),
                format!(
                    "`{ident}` needs #[wire(refuse)] or #[wire(warn)]: what to do with a field \
                     that veil does not read"
                ),
            ))
        }
    };
    let mut fields = Vec::new();
    let mut oneofs = Vec::new();
    let mut checks = Vec::new();
    let mut known = BTreeMap::new();
    let list: Vec<_> = match &s.fields {
        Fields::Named(f) => f.named.iter().collect(),
        Fields::Unit => Vec::new(),
        Fields::Unnamed(f) => {
            return Err(Error::new(f.span(), "WireKnown needs named fields"));
        }
    };
    for f in list {
        let Some(name) = &f.ident else { continue };
        let p = prost_attr(&f.attrs, name.span())?;
        for tag in &p.tags {
            if known.insert(*tag, name.unraw().to_string()).is_some() {
                return Err(Error::new(
                    name.span(),
                    format!("field {tag} is defined twice"),
                ));
            }
        }
        if matches!(p.shape, Shape::Oneof) {
            // 枝の属性は enum の側に書く
            if f.attrs.iter().any(|a| a.path().is_ident("wire")) {
                return Err(Error::new(
                    name.span(),
                    "put #[wire(values(...))] on the variant of the oneof",
                ));
            }
            let (t, tags) = (message_type(&f.ty), &p.tags);
            let variants = quote!(<#t as crate::mesh::wire::WireOneof>::VARIANTS);
            let text = format!(
                "{ident}.{}: `tags` and the numbers of the oneof enum differ",
                name.unraw()
            );
            // 違うと、表に抜けができる上に、prost の復号が panic する（`unreachable!`）
            checks.push(quote! {
                const _: () = ::core::assert!(
                    crate::mesh::wire::same_tags(&[#(#tags),*], #variants),
                    #text
                );
            });
            oneofs.push(variants);
        } else {
            fields.push(field_entry(&name.unraw().to_string(), &f.ty, &f.attrs, &p)?);
        }
    }
    for (tag, (at, _)) in &wire.rules {
        if let Some(name) = known.get(tag) {
            return Err(Error::new(
                *at,
                format!("field {tag} is defined in the type (`{name}`), so it cannot be declared"),
            ));
        }
    }
    let rules = wire.rules.values().map(|(_, r)| r);
    let opaque = wire.opaque;
    let name = ident.unraw().to_string();
    // 出すコードは全部絶対の道で書く（`use` で入れると、`Rule`・`Kind` という名前の prost の型と衝突する）
    Ok(quote! {
        const _: () = {
            #(#checks)*
            impl crate::mesh::wire::WireKnown for #ident {
                fn spec() -> &'static crate::mesh::wire::Spec {
                    static SPEC: crate::mesh::wire::Spec = crate::mesh::wire::Spec {
                        name: #name,
                        level: #level,
                        opaque: #opaque,
                        fields: &[#(#fields),*],
                        oneofs: &[#(#oneofs),*],
                        rules: &[#(#rules),*],
                    };
                    &SPEC
                }
            }
        };
    })
}

fn oneof(input: &DeriveInput, e: &DataEnum) -> Result<TokenStream> {
    if let Some(a) = input.attrs.iter().find(|a| a.path().is_ident("wire")) {
        return Err(Error::new(
            a.span(),
            "declare the numbers of a oneof on the message that holds it",
        ));
    }
    let ident = &input.ident;
    let mut seen = BTreeSet::new();
    let mut fields = Vec::new();
    for v in &e.variants {
        let p = prost_attr(&v.attrs, v.ident.span())?;
        if p.repeated || matches!(p.shape, Shape::Map(_) | Shape::Oneof) {
            return Err(Error::new(
                v.ident.span(),
                "a oneof variant must be a single value",
            ));
        }
        let ty = match &v.fields {
            Fields::Unnamed(f) if f.unnamed.len() == 1 => &f.unnamed[0].ty,
            _ => {
                return Err(Error::new(
                    v.ident.span(),
                    "a oneof variant must have one unnamed field",
                ))
            }
        };
        if !seen.insert(p.tags[0]) {
            return Err(Error::new(
                v.ident.span(),
                format!("field {} is defined twice", p.tags[0]),
            ));
        }
        // 道に書く名前は、proto の欄の名前の形にする
        let name = snake_case(&v.ident.unraw().to_string());
        fields.push(field_entry(&name, ty, &v.attrs, &p)?);
    }
    Ok(quote! {
        const _: () = {
            impl crate::mesh::wire::WireOneof for #ident {
                const VARIANTS: &'static [crate::mesh::wire::Field] = &[#(#fields),*];
            }
        };
    })
}

fn snake_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            out.push('_');
        }
        out.extend(c.to_lowercase());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `item` の導出の誤りの文。通ってしまったら `ok`
    fn error(item: TokenStream) -> String {
        match expand(item) {
            Ok(_) => "ok".into(),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn wire_macro_accepts_every_attribute_form() {
        let ok = [
            quote! {
                #[wire(refuse)]
                #[wire(ignore(31, "a", "not used"), warn(38, "b"))]
                #[wire(deny(34, "c"), ignore_default(23, "d", warn), ignore_default(24, "e", deny))]
                struct M {
                    #[prost(message, optional, boxed, tag = "1")]
                    a: Option<Box<M>>,
                    #[prost(int32, tag = "2")]
                    #[wire(values(0..=4, 6), deny)]
                    b: i32,
                    #[prost(map = "string, message", tag = "3")]
                    c: HashMap<String, M>,
                    #[prost(oneof = "m::Kind", tags = "4, 5")]
                    d: Option<m::Kind>,
                    #[prost(uint32, repeated, packed = "false", tag = "6")]
                    e: Vec<u32>,
                    #[prost(int32, tag = "7")]
                    #[wire(values(any, "a number, not an enum"))]
                    f: i32,
                }
            },
            quote! { #[wire(warn)] struct Empty {} },
            quote! { #[wire(close, close(13, "a"))] struct Leaf {} },
            quote! { #[wire(opaque("free-form"))] struct Any { #[prost(string, tag = "1")] a: String } },
            quote! { enum Kind { #[prost(message, tag = "4")] A(M), #[prost(bool, tag = "5")] B(bool) } },
        ];
        for item in ok {
            assert_eq!(error(item.clone()), "ok", "{item}");
        }
    }

    /// 宣言の書き違いは、どれも、番号か理由の分かる文でコンパイルを止める
    #[test]
    fn wire_macro_rejects_wrong_declarations() {
        let field = quote!(#[prost(bool, tag = "7")] a: bool);
        let cases = [
            (
                quote!(struct M { #field }),
                "`M` needs #[wire(refuse)] or #[wire(warn)]",
            ),
            (
                quote!(#[wire(refuse, warn)] struct M { #field }),
                "given twice",
            ),
            (
                quote!(#[wire(refuse, warn(7, "a"))] struct M { #field }),
                "field 7 is defined in the type (`a`)",
            ),
            (
                quote! {
                    #[wire(refuse, deny(4, "x"))]
                    struct M { #[prost(oneof = "K", tags = "3, 4")] k: Option<K> }
                },
                "field 4 is defined in the type (`k`)",
            ),
            (
                quote!(#[wire(refuse, warn(9, "b"))] #[wire(ignore(9, "b", "why"))] struct M { #field }),
                "field 9 is declared twice",
            ),
            (
                quote!(#[wire(refuse, ignore(9, "b", " "))] struct M { #field }),
                "the reason is empty",
            ),
            (
                quote!(#[wire(refuse, ignore(9, "b"))] struct M { #field }),
                "expected `,`",
            ),
            (
                quote!(#[wire(refuse, warn(9, ""))] struct M { #field }),
                "the field name is empty",
            ),
            (
                quote!(#[wire(refuse, warn(9, "b", "c"))] struct M { #field }),
                "unexpected argument",
            ),
            (
                quote!(#[wire(refuse, warn(0, "b"))] struct M { #field }),
                "a field number must be",
            ),
            (
                quote!(#[wire(refuse, warn(536870912, "b"))] struct M { #field }),
                "a field number must be",
            ),
            (
                quote!(#[wire(refuse, skip(9, "b"))] struct M { #field }),
                "expected `deny`",
            ),
            (
                quote!(#[wire(refuse, ignore_default(9, "b", refuse))] struct M { #field }),
                "expected `warn` or `deny`",
            ),
            (
                quote!(#[wire(refuse, opaque("why"))] struct M { #field }),
                "takes no other declaration",
            ),
            (
                quote!(#[wire(opaque(""))] struct M { #field }),
                "the reason is empty",
            ),
            (
                quote!(
                    #[wire(refuse)]
                    enum K {
                        #[prost(bool, tag = "7")]
                        A(bool),
                    }
                ),
                "on the message that holds it",
            ),
        ];
        for (item, want) in cases {
            let got = error(item.clone());
            assert!(got.contains(want), "{item}: got {got:?}, want {want:?}");
        }
    }

    #[test]
    fn wire_macro_rejects_what_it_cannot_put_in_the_table() {
        let cases = [
            (quote!(a: bool), "needs a #[prost(...)] attribute"),
            (quote!(#[prost(bool)] a: bool), "needs an explicit `tag`"),
            (
                quote!(#[prost(group, tag = "1")] a: Option<G>),
                "does not support this prost attribute",
            ),
            (
                quote!(#[prost(map = "int32, string", tag = "1")] a: HashMap<i32, String>),
                "string keys",
            ),
            (
                quote!(#[prost(bool, tag = "1")] a: bool, #[prost(bool, tag = "1")] b: bool),
                "field 1 is defined twice",
            ),
            (
                quote!(#[prost(string, tag = "1")] #[wire(values(0..=1))] a: String),
                "needs an int32",
            ),
            (
                quote!(#[prost(int32, tag = "1")] #[wire(values(0..4))] a: i32),
                "write a range as",
            ),
            (
                quote!(#[prost(int32, tag = "1")] #[wire(values(4..=0))] a: i32),
                "the range is empty",
            ),
            (
                quote!(#[prost(int32, tag = "1")] #[wire(values())] a: i32),
                "at least one value",
            ),
            (
                quote!(#[prost(int32, tag = "1")] a: i32),
                "an int32 field needs",
            ),
            (
                quote!(#[prost(int32, tag = "1")] #[wire(values(any, " "))] a: i32),
                "the reason is empty",
            ),
            (
                quote!(#[prost(int32, tag = "1")] #[wire(values(any, "why"), deny)] a: i32),
                "need `values(...)` first",
            ),
            (
                quote!(#[prost(string, tag = "1")] #[wire(values(any, "why"))] a: String),
                "needs an int32",
            ),
            (
                quote!(#[prost(int32, tag = "1")] #[wire(deny)] a: i32),
                "need `values(...)` first",
            ),
            (
                quote!(#[prost(int32, tag = "1")] #[wire(ignore(2, "b", "c"))] a: i32),
                "on the type",
            ),
            (
                quote!(#[prost(oneof = "K", tags = "1, 2")] #[wire(values(0..=1))] a: Option<K>),
                "on the variant of the oneof",
            ),
        ];
        for (fields, want) in cases {
            let got = error(quote!(#[wire(refuse)] struct M { #fields }));
            assert!(got.contains(want), "{fields}: got {got:?}, want {want:?}");
        }
        let got = error(quote!(
            #[wire(refuse)]
            struct M<T> {
                #[prost(message, tag = "1")]
                a: Option<T>,
            }
        ));
        assert!(got.contains("generic"), "{got}");
    }
}
