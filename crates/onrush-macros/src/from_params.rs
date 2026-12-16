use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Error, Fields, LitStr, Path};

pub fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let web = super::web_path()?;
    let name = &input.ident;
    let Data::Struct(ref data) = input.data else {
        return Err(Error::new_spanned(name, "FromParams needs a struct"));
    };
    let Fields::Named(fields) = &data.fields else {
        return Err(Error::new_spanned(name, "use named form fields"));
    };
    let mut validate = None;
    let mut locale = None;
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("form")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("locale") && locale.is_none() {
                let tag: LitStr = meta.value()?.parse()?;
                if tag.value().trim().is_empty() {
                    return Err(meta.error("locale cannot be empty"));
                }
                locale = Some(quote!(let locale=#tag;));
            } else if meta.path.is_ident("validate") && validate.is_none() {
                let path: Path = meta.value()?.parse()?;
                validate = Some(quote!(#path(&value)?;));
            } else {
                return Err(meta.error("expected one validate = path or locale = \"tag\""));
            }
            Ok(())
        })?;
    }
    let mut reads = Vec::new();
    let mut assignments = Vec::new();
    for (i, field) in fields.named.iter().enumerate() {
        let ident = field.ident.as_ref().unwrap();
        let ty = &field.ty;
        let temp = format_ident!("__rush_form_field_{i}");
        let key = ident.to_string();
        let key = key.trim_start_matches("r#");
        let mut read = None;
        let mut trim = false;
        let mut required = false;
        let mut default = false;
        let mut present = false;
        let mut check = None;
        for attr in field.attrs.iter().filter(|a| a.path().is_ident("form")) {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("validate") && check.is_none() {
                    let path: Path = meta.value()?.parse()?;
                    check = Some(quote!(#path(&value)?;));
                } else if meta.path.is_ident("trim") && !trim {
                    trim = true;
                } else if meta.path.is_ident("required") && !required {
                    required = true;
                } else if meta.path.is_ident("present") && !present {
                    present = true;
                } else if meta.path.is_ident("default") && !default {
                    default = true;
                } else if read.is_some() {
                    return Err(meta.error("choose one form field mode"));
                } else if meta.path.is_ident("rows") {
                    read = Some(quote!(params.typed_rows_in(#key,locale)?));
                } else if meta.path.is_ident("repeated") {
                    read = Some(quote!(params.repeated_in(#key,locale)?));
                } else if meta.path.is_ident("prefix") {
                    let prefix: LitStr = meta.value()?.parse()?;
                    if prefix.value().is_empty() {
                        return Err(meta.error("prefix cannot be empty"));
                    }
                    read = Some(quote!(params.prefixed_in(#prefix,locale)?));
                } else {
                    return Err(meta.error("unknown or duplicate form attribute"));
                }
                Ok(())
            })?;
        }
        if [required, present, default, read.is_some()]
            .into_iter()
            .filter(|x| *x)
            .count()
            > 1
            || (trim && read.is_some())
        {
            return Err(Error::new_spanned(field, "conflicting form field modes"));
        }
        let read=read.unwrap_or_else(||{
            let trim=trim.then(||quote!(.map(str::trim)));
            let scalar=quote!(params.single(#key)? #trim);
            if required {
                quote!(<#ty as #web::FormValue>::parse_in(#web::FormFields::required(#scalar)?,locale)?)
            }else if default{
                quote!(match #scalar {Some(v)=><#ty as #web::FormValue>::parse_in(v,locale)?,None=>::core::default::Default::default()})
            }else if present{
                let trim=trim.as_ref().map(|_|quote!(.trim()));
                quote!(<#ty as #web::FormValue>::parse_in(params.required_value(#key)? #trim,locale)?)
            }else{
                quote!(<#ty as #web::FormValue>::from_scalar_in(#scalar,locale)?)
            }
        });
        reads.push(quote! {
            let #temp=errors.capture(#key,(|| -> #web::FormResult<#ty>{
                let value:#ty=#read;
                #check
                ::core::result::Result::Ok(value)
            })())?;
        });
        assignments.push(quote!(#ident:#temp.expect("field errors checked")));
    }
    let (imp, ty, wh) = input.generics.split_for_impl();
    Ok(quote! {
        impl #imp #web::FromParams for #name #ty #wh {
            fn from_params(params: &#web::Params) -> #web::FormResult<Self> {
                <Self as #web::FromParams>::from_params_in(params,"en")
            }
            fn from_params_in(params: &#web::Params,locale:&str) -> #web::FormResult<Self> {
                #locale
                let mut errors=#web::FormFields::default();
                #(#reads)*
                errors.finish()?;
                let value = Self {#(#assignments),*};
                #validate
                ::core::result::Result::Ok(value)
            }
        }
    })
}
