use std::collections::BTreeMap;

pub fn core_shape(source: &str) -> syn::Result<BTreeMap<String, usize>> {
    let parsed = syn::parse_file(source)?;
    let mut shape = CoreShape::default();
    syn::visit::visit_file(&mut shape, &parsed);
    Ok(shape.counts)
}

pub fn added(before: &BTreeMap<String, usize>, after: &BTreeMap<String, usize>) -> Vec<String> {
    after
        .iter()
        .flat_map(|(shape, count)| {
            let added = count.saturating_sub(before.get(shape).copied().unwrap_or(0));
            std::iter::repeat_n(shape.clone(), added)
        })
        .collect()
}

#[derive(Default)]
struct CoreShape {
    counts: BTreeMap<String, usize>,
    scope: Vec<String>,
}

impl CoreShape {
    fn count(&mut self, shape: String) {
        *self.counts.entry(shape).or_default() += 1;
    }

    fn within(&self) -> String {
        if self.scope.is_empty() {
            "file scope".to_string()
        } else {
            format!("fn {}", self.scope.join("::"))
        }
    }

    fn count_let(&mut self, pattern: &syn::Pat) {
        let mut names = Vec::new();
        named_patterns(pattern, &mut names);
        for name in names {
            let shape = format!("let pattern in {} on {name}", self.within());
            self.count(shape);
        }
    }

    fn scoped(&mut self, name: String, visit: impl FnOnce(&mut Self)) {
        self.scope.push(name);
        visit(self);
        self.scope.pop();
    }
}

impl<'ast> syn::visit::Visit<'ast> for CoreShape {
    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        for variant in &item.variants {
            self.count(format!("enum variant {}::{}", item.ident, variant.ident));
        }
        syn::visit::visit_item_enum(self, item);
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        self.count(format!("const {}", item.ident));
        syn::visit::visit_item_const(self, item);
    }

    fn visit_impl_item_const(&mut self, item: &'ast syn::ImplItemConst) {
        self.count(format!("const {}", item.ident));
        syn::visit::visit_impl_item_const(self, item);
    }

    fn visit_trait_item_const(&mut self, item: &'ast syn::TraitItemConst) {
        self.count(format!("const {}", item.ident));
        syn::visit::visit_trait_item_const(self, item);
    }

    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        self.count(format!("static {}", item.ident));
        syn::visit::visit_item_static(self, item);
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.scoped(item.sig.ident.to_string(), |shape| {
            syn::visit::visit_item_fn(shape, item)
        });
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        self.scoped(rendered(&item.self_ty), |shape| {
            syn::visit::visit_item_impl(shape, item)
        });
    }

    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        self.scoped(item.ident.to_string(), |shape| {
            syn::visit::visit_item_trait(shape, item)
        });
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.scoped(item.sig.ident.to_string(), |shape| {
            syn::visit::visit_impl_item_fn(shape, item)
        });
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        self.scoped(item.sig.ident.to_string(), |shape| {
            syn::visit::visit_trait_item_fn(shape, item)
        });
    }

    fn visit_expr_binary(&mut self, expr: &'ast syn::ExprBinary) {
        if matches!(expr.op, syn::BinOp::Eq(_) | syn::BinOp::Ne(_)) {
            let mut names: Vec<String> = [&*expr.left, &*expr.right]
                .into_iter()
                .filter_map(named_operand)
                .collect();
            names.sort();
            if !names.is_empty() {
                let shape = format!(
                    "name comparison in {} against {}",
                    self.within(),
                    names.join(" and ")
                );
                self.count(shape);
            }
        }
        syn::visit::visit_expr_binary(self, expr);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if mac
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "matches")
            && names_a_name(mac.tokens.clone())
        {
            let shape = format!("matches! in {}: {}", self.within(), mac.tokens);
            self.count(shape);
        }
        syn::visit::visit_macro(self, mac);
    }

    fn visit_expr_let(&mut self, expr: &'ast syn::ExprLet) {
        self.count_let(&expr.pat);
        syn::visit::visit_expr_let(self, expr);
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if local
            .init
            .as_ref()
            .is_some_and(|init| init.diverge.is_some())
        {
            self.count_let(&local.pat);
        }
        syn::visit::visit_local(self, local);
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        let mut names = Vec::new();
        named_patterns(&arm.pat, &mut names);
        for name in names {
            let shape = format!("match arm in {} on {name}", self.within());
            self.count(shape);
        }
        if let Some((_, guard)) = arm
            .guard
            .as_ref()
            .filter(|(_, guard)| names_a_name(quote::ToTokens::to_token_stream(&**guard)))
        {
            let shape = format!("match guard in {}: if {}", self.within(), rendered(guard));
            self.count(shape);
        }
        syn::visit::visit_arm(self, arm);
    }
}

fn rendered(tokens: &impl quote::ToTokens) -> String {
    tokens.to_token_stream().to_string()
}

fn names_a_name(tokens: proc_macro2::TokenStream) -> bool {
    tokens.into_iter().any(|token| match token {
        proc_macro2::TokenTree::Group(group) => names_a_name(group.stream()),
        proc_macro2::TokenTree::Ident(ident) => const_name(&ident),
        proc_macro2::TokenTree::Literal(literal) => {
            let text = literal.to_string();
            text.starts_with('"') || text.starts_with("r\"") || text.starts_with("r#")
        }
        proc_macro2::TokenTree::Punct(_) => false,
    })
}

fn const_path(path: &syn::Path) -> bool {
    path.segments
        .last()
        .is_some_and(|segment| const_name(&segment.ident))
}

fn const_name(ident: &syn::Ident) -> bool {
    let name = ident.to_string();
    name.chars().any(|c| c.is_ascii_uppercase())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn named_operand(expr: &syn::Expr) -> Option<String> {
    match expr {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(name),
            ..
        }) => Some(format!("{:?}", name.value())),
        syn::Expr::Path(path) if const_path(&path.path) => Some(rendered(path).replace(' ', "")),
        syn::Expr::Field(field) => {
            named_operand(&field.base).map(|base| format!("{base}.{}", rendered(&field.member)))
        }
        syn::Expr::MethodCall(call) => named_operand(&call.receiver),
        syn::Expr::Reference(inner) => named_operand(&inner.expr),
        syn::Expr::Paren(inner) => named_operand(&inner.expr),
        _ => None,
    }
}

fn named_patterns(pattern: &syn::Pat, names: &mut Vec<String>) {
    match pattern {
        syn::Pat::Lit(syn::PatLit {
            lit: syn::Lit::Str(name),
            ..
        }) => names.push(format!("{:?}", name.value())),
        syn::Pat::Path(path) if const_path(&path.path) => {
            names.push(rendered(path).replace(' ', ""))
        }
        syn::Pat::Ident(binding) => match &binding.subpat {
            Some((_, inner)) => named_patterns(inner, names),
            None if const_name(&binding.ident) => names.push(binding.ident.to_string()),
            None => {}
        },
        syn::Pat::Struct(structure) => structure
            .fields
            .iter()
            .for_each(|field| named_patterns(&field.pat, names)),
        syn::Pat::Or(alternatives) => alternatives
            .cases
            .iter()
            .for_each(|case| named_patterns(case, names)),
        syn::Pat::Paren(inner) => named_patterns(&inner.pat, names),
        syn::Pat::Reference(inner) => named_patterns(&inner.pat, names),
        syn::Pat::Tuple(tuple) => tuple
            .elems
            .iter()
            .for_each(|element| named_patterns(element, names)),
        syn::Pat::TupleStruct(tuple) => tuple
            .elems
            .iter()
            .for_each(|element| named_patterns(element, names)),
        syn::Pat::Slice(slice) => slice
            .elems
            .iter()
            .for_each(|element| named_patterns(element, names)),
        _ => {}
    }
}
