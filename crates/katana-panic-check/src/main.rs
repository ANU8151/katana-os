//! Source gate for all target variants, including code disabled on the CI host.
//! Rust token trees handle comments, literals and balanced delimiters. Ask syn
//! for the end of a test statement instead of guessing from braces or lines.
use proc_macro2::{TokenStream, TokenTree};
use std::collections::BTreeSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use syn::parse::{ParseStream, Parser};
use syn::punctuated::Punctuated;
use syn::{Attribute, Meta, Token};

/// Evaluate only the test flag. A platform or feature condition could be true
/// on a production node even if it is false on the machine running this gate.
fn production(predicate: &Meta) -> syn::Result<Option<bool>> {
    if predicate.path().is_ident("test") {
        return Ok(Some(false));
    }
    let Meta::List(list) = predicate else {
        return Ok(None);
    };
    if !list.path.is_ident("not") && !list.path.is_ident("any") && !list.path.is_ident("all") {
        return Ok(None);
    }
    let args = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
    if list.path.is_ident("not") && args.len() == 1 {
        return Ok(production(&args[0])?.map(|v| !v));
    }
    let all = list.path.is_ident("all");
    let mut result = Some(all);
    for arg in args {
        match production(&arg)? {
            Some(value) if value != all => return Ok(Some(value)),
            None => result = None,
            _ => {}
        }
    }
    Ok(result)
}

fn test_only(attrs: &[Attribute]) -> syn::Result<bool> {
    for attr in attrs {
        if attr
            .path()
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "test")
        {
            return Ok(true);
        }
        if attr.path().is_ident("cfg") && production(&attr.parse_args()?)? == Some(false) {
            return Ok(true);
        }
    }
    Ok(false)
}

// An out-of-line test module can contain unannotated helper functions.
// Exempt it by its declaration, never just because the file is named tests.rs.
#[derive(Default)]
struct Scan {
    sites: BTreeSet<(PathBuf, usize)>,
    test_modules: BTreeSet<PathBuf>,
    live_modules: BTreeSet<PathBuf>,
}

impl Scan {
    // A file declared under both cfg(test) and a production cfg must be checked.
    fn module(&mut self, file: &Path, dir: &Path, module: &syn::ItemMod, test: bool) {
        let modules = if test {
            &mut self.test_modules
        } else {
            &mut self.live_modules
        };
        for attr in &module.attrs {
            if attr.path().is_ident("path") {
                if let Meta::NameValue(value) = &attr.meta {
                    if let syn::Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Str(path),
                        ..
                    }) = &value.value
                    {
                        modules.insert(file.with_file_name(path.value()));
                    }
                }
                return;
            }
        }
        let name = module.ident.to_string();
        modules.insert(dir.join(format!("{name}.rs")));
        modules.insert(dir.join(name));
    }

    fn scan(&mut self, input: ParseStream, path: &Path, module_dir: &Path) -> syn::Result<()> {
        if test_only(&input.call(Attribute::parse_inner)?)? {
            input.parse::<TokenStream>()?;
            return Ok(());
        }
        let mut after_fn = false;
        while !input.is_empty() {
            if input.peek(Token![#]) && input.peek2(syn::token::Bracket) {
                let attrs = input.fork().call(Attribute::parse_outer)?;
                if test_only(&attrs)? {
                    if let syn::Stmt::Item(syn::Item::Mod(module)) = input.parse::<syn::Stmt>()? {
                        if module.content.is_none() {
                            self.module(path, module_dir, &module, true);
                        }
                    }
                    continue;
                }
                // A production module can alias a test-looking filename.
                if let Ok(module) = input.fork().parse::<syn::ItemMod>() {
                    if module.content.is_none() {
                        self.module(path, module_dir, &module, false);
                    }
                }
                input.call(Attribute::parse_outer)?;
                continue;
            }
            if input.peek(Token![mod]) && input.peek2(syn::Ident) && input.peek3(Token![;]) {
                let module = input.parse::<syn::ItemMod>()?;
                self.module(path, module_dir, &module, false);
                continue;
            }
            // An inline module changes the directory of its out-of-line children.
            if input.peek(Token![mod]) && input.peek2(syn::Ident) && input.peek3(syn::token::Brace)
            {
                input.parse::<Token![mod]>()?;
                let name = input.parse::<syn::Ident>()?;
                let inner;
                syn::braced!(inner in input);
                self.scan(&inner, path, &module_dir.join(name.to_string()))?;
                continue;
            }
            let declaration = input.peek(Token![fn]);
            match input.parse::<TokenTree>()? {
                TokenTree::Group(group) => {
                    (|inner: ParseStream| self.scan(inner, path, module_dir))
                        .parse2(group.stream())?;
                }
                TokenTree::Ident(ident) => {
                    let raw = ident.to_string();
                    let name = raw.strip_prefix("r#").unwrap_or(&raw);
                    let banned = match name {
                        "unwrap" | "expect" | "unwrap_err" | "expect_err" => {
                            input.peek(syn::token::Paren)
                        }
                        "panic" | "unreachable" | "todo" | "unimplemented" | "assert"
                        | "assert_eq" | "assert_ne" => input.peek(Token![!]),
                        _ => false,
                    };
                    if banned && !after_fn {
                        self.sites
                            .insert((path.to_owned(), ident.span().start().line));
                    }
                }
                _ => {}
            }
            after_fn = declaration;
        }
        Ok(())
    }
}

fn main() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let mut paths = String::new();
    io::stdin().read_to_string(&mut paths)?;
    if paths.is_empty() || !paths.ends_with('\0') {
        return Err("empty or incomplete production source list".into());
    }
    let mut scan = Scan::default();
    for path in paths.split_terminator('\0').map(Path::new) {
        let name = path.file_stem().ok_or("empty Rust source path")?;
        let parent = path.parent().ok_or("missing source directory")?;
        let module_dir = match name.to_str() {
            Some("main" | "lib" | "mod") => parent.to_owned(),
            _ => parent.join(name),
        };
        let source = std::fs::read_to_string(path)
            .map_err(|error| format!("read {}: {error}", path.display()))?;
        (|input: ParseStream| scan.scan(input, path, &module_dir))
            .parse_str(&source)
            .map_err(|error| {
                format!("{}:{}: {error}", path.display(), error.span().start().line)
            })?;
    }
    scan.test_modules
        .retain(|path| !scan.live_modules.contains(path));
    let mut failed = false;
    for (path, line) in scan.sites {
        if !matches!(
            path.file_name().and_then(|s| s.to_str()),
            Some("main.rs" | "lib.rs")
        ) && !scan.live_modules.contains(&path)
            && path.ancestors().any(|p| scan.test_modules.contains(p))
        {
            continue;
        }
        eprintln!(
            "{}:{line}:{}",
            path.display(),
            std::fs::read_to_string(&path)?
                .lines()
                .nth(line - 1)
                .ok_or("source changed during panic scan")?
        );
        failed = true;
    }
    if failed {
        eprintln!("production panic hardening check failed");
        Ok(ExitCode::FAILURE)
    } else {
        Ok(ExitCode::SUCCESS)
    }
}
