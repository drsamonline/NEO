//! Semantic Analyzer Module - Simplified for v1

use nova_common::{AstNode, Diagnostic, Program, Item, Function, UseDecl, ImplBlock, Diagnostics, Symbol, SymbolKind, Span};
use std::collections::HashMap;

pub mod types;
pub mod checker;
pub mod resolver;

use self::types::Type;

/// The function whose body is currently being checked, so `return` can be
/// validated against its declared return type.
#[derive(Clone)]
struct ReturnContext {
    name: String,
    typ: Option<Type>,
    span: Span,
    /// The function's generic parameters; a return type naming one of them is
    /// not compared before instantiation.
    generics: Vec<String>,
}

/// Declared shape of a user function: what calls are checked against.
#[derive(Clone)]
struct FunctionSig {
    params: Vec<Type>,
    return_type: Option<Type>,
    generics: Vec<String>,
}

/// Semantic analyzer context
pub struct SemanticAnalyzer {
    pub diagnostics: Diagnostics,
    pub symbol_table: nova_common::SymbolTable,
    /// Names given away in the function being checked (ADR 0017, step 2).
    moved: std::collections::HashSet<String>,
    /// Declared functions, used to type call results and check arguments.
    signatures: HashMap<String, FunctionSig>,
    /// Stack of enclosing functions during body checking.
    return_context: Vec<ReturnContext>,
    /// Local variable types (parameters and annotated `let`s), innermost last.
    type_scopes: Vec<HashMap<String, Type>>,
    /// Struct name -> field name -> declared type.
    struct_fields: HashMap<String, HashMap<String, Type>>,
    /// Modules named by `use`. A dotted call whose head is one of these is a qualified call
    /// (ADR 0018), not a field access on a variable.
    imported_modules: std::collections::HashSet<String>,
    /// Which module declared each function name, and the names two modules both declare.
    /// A name in `ambiguous` is legal to import but must be written qualified (ADR 0019).
    function_modules: HashMap<String, String>,
    /// Name -> every module that declares it, for a name more than one module declares.
    ambiguous: HashMap<String, Vec<String>>,
    /// Span of the expression currently being checked, so nested identifiers that
    /// are not individually spanned still report a useful location.
    current_span: Option<Span>,
}

impl SemanticAnalyzer {
    pub fn new() -> Self {
        let mut analyzer = Self {
            diagnostics: Diagnostics::new(),
            symbol_table: nova_common::SymbolTable::new(),
            moved: std::collections::HashSet::new(),
            signatures: HashMap::new(),
            return_context: Vec::new(),
            type_scopes: Vec::new(),
            struct_fields: HashMap::new(),
            imported_modules: std::collections::HashSet::new(),
            function_modules: HashMap::new(),
            ambiguous: HashMap::new(),
            current_span: None,
        };
        
        // Register built-in functions
        analyzer.register_builtins();
        
        analyzer
    }
    
    /// Register built-in functions and types
    fn register_builtins(&mut self) {
        // Register print function
        let print_symbol = Symbol::new(
            "print".to_string(),
            SymbolKind::Function,
            Span::default(),
        );
        let _ = self.symbol_table.insert(print_symbol);
        
        // Register println function
        let println_symbol = Symbol::new(
            "println".to_string(),
            SymbolKind::Function,
            Span::default(),
        );
        let _ = self.symbol_table.insert(println_symbol);
        
        // `clone` is a compiler builtin: what it does depends on the argument's type, which
        // the library cannot dispatch on. Declared here so a call is not "undefined name".
        let clone_symbol = Symbol::new(
            "clone".to_string(),
            SymbolKind::Function,
            Span::default(),
        );
        let _ = self.symbol_table.insert(clone_symbol);

        // `panic` is **not** declared here. It is a standard-library function
        // (`core.nova`: `fn panic(message: String) -> !` wrapping `__builtin_panic`), and
        // declaring it as a builtin meant a program without `use core;` passed semantic
        // analysis and emitted a C call to `panic`, which the runtime does not define:
        // `error: call to undeclared function 'panic'`. `print` stays a builtin because the
        // runtime *does* declare `print`; the rule is that this list matches the C shim.
    }

    /// Analyze a complete program
    pub fn analyze(&mut self, program: &Program) -> Result<(), ()> {
        self.symbol_table.enter_scope(); // Global scope
        
        // First pass: collect declarations
        for item in &program.items {
            self.collect_declaration(item);
        }
        
        // Second pass: check bodies
        for item in &program.items {
            self.check_item(item);
        }
        
        if let Some(_) = self.symbol_table.exit_scope() {}
        
        if self.diagnostics.has_errors() {
            Err(())
        } else {
            Ok(())
        }
    }

    /// Collect declarations (first pass)
    /// Record the arguments a call gives away (ADR 0017, step 2).
    ///
    /// Called from both call paths: the parser wraps every expression in `Spanned`, so a call
    /// reaches the wrapped branch and would otherwise never see this.
    /// Mark one expression as given away, if it is a non-`Copy` name.
    fn mark_moved_value(&mut self, expr: &nova_common::Expr) {
        let mut inner = expr;
        while let nova_common::Expr::Spanned(wrapped, _) = inner {
            inner = wrapped;
        }
        if let nova_common::Expr::Identifier(name) = inner {
            // Enforced only where the remedy exists. `clone` covers `String` and nothing else
            // yet, and a rule that says "clone it" about a value that cannot be cloned is a
            // trap, not a rule. Measured before enforcing: the shipped example `array_ops.nova`
            // passes an array it reuses, and there is no way for it to comply.
            let movable = self
                .lookup_variable_type(name)
                .map(|type_| Self::is_cloneable(&type_))
                .unwrap_or(false);
            if movable {
                self.moved.insert(name.clone());
            }
        }
    }

    /// Whether `clone` can copy this type, and therefore whether a move can be undone.
    ///
    /// ADR 0017 step 5. A move is only an error where the help line's advice is possible: for a
    /// `String` today. Arrays, structs and closures are non-`Copy` but not cloneable, so passing
    /// one is not reported — the rule would be demanding something the language cannot do.
    fn is_cloneable(type_: &Type) -> bool {
        matches!(type_, Type::String | Type::Array(_))
    }

    /// Whether a type is copied by assignment, or moved. ADR 0017, step 1.
    ///
    /// Scalars, references and pointers are `Copy`: assigning one gives the other a value and
    /// both stay usable. Arrays, functions, structs and enums are not — they own something, and
    /// "copying" them shares it, which is how a program changes data it did not mean to.
    ///
    /// An unknown or error type counts as `Copy`. A false negative costs a missed warning; a
    /// false positive costs noise in a warning-only pass, and noise is what teaches people to
    /// ignore warnings.
    fn is_copy(type_: &Type) -> bool {
        match type_ {
            Type::Int | Type::Float | Type::Bool | Type::Char | Type::Unit | Type::Never => true,
            // A `String` owns a heap buffer: copying it shares the pointer.
            Type::String => false,
            Type::Ref { .. } | Type::Ptr { .. } => true,
            Type::Tuple(elements) => elements.iter().all(Self::is_copy),
            Type::Array(_) | Type::Slice(_) | Type::Function { .. } => false,
            Type::Struct(_) | Type::Enum(_) => false,
            Type::Module | Type::Range | Type::Unknown | Type::Error => true,
        }
    }

    /// The analyser's `Type` as the one a `Symbol` stores.
    ///
    /// There are two type representations in this compiler — the analyser's enum and
    /// `nova_common::Type` with its `TypeKind` — and `Symbol::typ` holds the second. Without this
    /// conversion a binding could not record what inference worked out.
    fn to_common(type_: &Type) -> nova_common::Type {
        use nova_common::{PrimitiveType, Type as Common, TypeKind};
        match type_ {
            Type::Int => Common::new(TypeKind::Primitive(PrimitiveType::I64)),
            Type::Float => Common::new(TypeKind::Primitive(PrimitiveType::F64)),
            Type::Bool => Common::new(TypeKind::Primitive(PrimitiveType::Bool)),
            Type::Char => Common::new(TypeKind::Primitive(PrimitiveType::Char)),
            Type::Unit => Common::new(TypeKind::Primitive(PrimitiveType::Unit)),
            Type::Never => Common::new(TypeKind::Primitive(PrimitiveType::Never)),
            Type::String => Common::new(TypeKind::Struct("String".to_string())),
            Type::Array(inner) | Type::Slice(inner) => {
                Common::new(TypeKind::Array(std::rc::Rc::new(Self::to_common(inner)), 0))
            }
            Type::Tuple(elements) => {
                Common::new(TypeKind::Tuple(elements.iter().map(Self::to_common).collect()))
            }
            Type::Function { params, return_type } => Common::new(TypeKind::Function(
                params.iter().map(Self::to_common).collect(),
                std::rc::Rc::new(Self::to_common(return_type)),
            )),
            Type::Ref { mutable, target } | Type::Ptr { mutable, target } => {
                Common::new(TypeKind::Pointer(
                    std::rc::Rc::new(Self::to_common(target)),
                    *mutable,
                ))
            }
            Type::Struct(name) => Common::new(TypeKind::Struct(name.clone())),
            Type::Enum(name) => Common::new(TypeKind::Enum(name.clone())),
            Type::Module | Type::Range | Type::Unknown | Type::Error => {
                Common::new(TypeKind::Error)
            }
        }
    }

    /// Declare a symbol, reporting a duplicate in the same scope.
    ///
    /// `SymbolTable::insert` returns the symbol it replaced, and every call site used to write
    /// `let _ =` and drop it — so the second declaration silently won and the first was gone.
    /// The function case showed what that costs: a user `fn find` was replaced by the standard
    /// library's `find<T>` and the emitted C called the wrong signature. Variables had the same
    /// hole, one declaration form at a time.
    ///
    /// Shadowing across scopes is still allowed: `insert` looks only at the current scope, so a
    /// name may be reused inside an inner block.
    fn declare(&mut self, symbol: Symbol) {
        let span = symbol.span;
        let name = symbol.name.clone();
        if let Err(previous) = self.symbol_table.insert(symbol) {
            let mut diag = Diagnostic::error(format!(
                "`{name}` is declared twice in this scope: once here and once at line {}",
                previous.span.start.line
            ))
            .with_code("E0308")
            .with_help("rename one of them, or move one into an inner block");
            diag = diag.with_span(span);
            self.diagnostics.push(diag);
        }
    }

    fn collect_declaration(&mut self, item: &Item) {
        match item {
            Item::Function(func) => {
                // Two modules declaring one name is not a duplicate definition: it is an
                // ambiguity, and the qualified call `module.name` resolves it (ADR 0019). The
                // name is kept once in the symbol table so the qualified form can be checked,
                // and recorded as ambiguous so an unqualified use can be rejected.
                if let Some(module) = &func.module {
                    match self.function_modules.get(&func.name) {
                        Some(existing) if existing != module => {
                            let modules = self
                                .ambiguous
                                .entry(func.name.clone())
                                .or_insert_with(|| vec![existing.clone()]);
                            if !modules.contains(module) {
                                modules.push(module.clone());
                            }
                            // The second module's signature still has to be recorded, or the
                            // qualified form `beta.shared` is reported as missing. It is
                            // recorded under `module::name` only — the bare name belongs to the
                            // first declaration, and an unqualified use is an error anyway.
                            self.signatures.insert(
                                format!("{module}::{}", func.name),
                                FunctionSig {
                                    params: func
                                        .params
                                        .iter()
                                        .map(|param| {
                                            type_from_name(&crate::lowerer::type_display(&param.typ))
                                        })
                                        .collect(),
                                    return_type: func.return_type.as_ref().map(|t| {
                                        type_from_name(&crate::lowerer::type_display(t))
                                    }),
                                    generics: func.generics.clone(),
                                },
                            );
                            return;
                        }
                        Some(_) => return,
                        None => {
                            self.function_modules
                                .insert(func.name.clone(), module.clone());
                        }
                    }
                }
                // Don't set type yet - function types are complex
                let symbol = Symbol::new(func.name.clone(), SymbolKind::Function, func.span);
                // `insert` returns the symbol it replaced, and every caller used to discard
                // that: a second `fn find` silently overwrote the first, and a user function
                // whose name matched a standard-library one was replaced by it — the emitted C
                // then called the library's signature with the user's arguments. Rejecting is
                // the only honest answer: two definitions of one name is not a program.
                if let Err(previous) = self.symbol_table.insert(symbol) {
                    let mut diag = Diagnostic::error(format!(
                        "`{}` is defined twice: once here and once at line {}",
                        func.name, previous.span.start.line
                    ))
                    .with_code("E0308")
                    .with_help(
                        "rename one of them. A function may not share its name with another \
                         function, including one it imported from the standard library",
                    );
                    diag = diag.with_span(func.span);
                    self.diagnostics.push(diag);
                    return;
                }
                // Remember the declared return type so `return` can be checked
                // against it and calls can be typed.
                let signature = FunctionSig {
                    params: func
                        .params
                        .iter()
                        .map(|param| type_from_name(&crate::lowerer::type_display(&param.typ)))
                        .collect(),
                    return_type: func
                        .return_type
                        .as_ref()
                        .map(|t| type_from_name(&crate::lowerer::type_display(t))),
                    generics: func.generics.clone(),
                };
                // A module's function is also reachable under `module::name`, so a qualified
                // call is checked against the right signature when two modules share a name
                // (ADR 0019). The bare name stays for the unqualified case, which is only
                // legal while the name is unambiguous.
                if let Some(module) = &func.module {
                    self.signatures
                        .insert(format!("{module}::{}", func.name), signature.clone());
                }
                self.signatures.insert(func.name.clone(), signature);
            }
            Item::Struct(struct_def) => {
                let symbol = Symbol::new(struct_def.name.clone(), SymbolKind::Struct, struct_def.span);
                let _ = self.symbol_table.insert(symbol);
                self.struct_fields.insert(
                    struct_def.name.clone(),
                    struct_def
                        .fields
                        .iter()
                        .map(|field| {
                            (field.name.clone(), type_from_name(&crate::lowerer::type_display(&field.typ)))
                        })
                        .collect(),
                );
            }
            Item::Enum(enum_def) => {
                let symbol = Symbol::new(enum_def.name.clone(), SymbolKind::Enum, enum_def.span);
                let _ = self.symbol_table.insert(symbol);
            }
            Item::Const(const_def) => {
                // Don't set type yet - will be inferred or checked later
                let symbol = Symbol::new(const_def.name.clone(), SymbolKind::Const, const_def.span);
                let _ = self.symbol_table.insert(symbol);
            }
            Item::Use(use_decl) => {
                self.resolve_use_decl(use_decl);
            }
            Item::Mod(module_decl) => {
                let symbol = Symbol::new(module_decl.name.clone(), SymbolKind::Module, module_decl.span);
                let _ = self.symbol_table.insert(symbol);
            }
            Item::Impl(_impl_block) => {
                // Handle impl blocks in second pass
            }
            Item::TypeAlias(_type_alias) => {
                // Handle type aliases
            }
        }
    }

    /// Check item bodies (second pass)
    fn check_item(&mut self, item: &Item) {
        match item {
            Item::Function(func) => {
                self.check_function(func);
            }
            Item::Const(const_def) => {
                // Check const value expression
                self.check_expr(&const_def.value);
            }
            Item::Impl(impl_block) => {
                self.check_impl_block(impl_block);
            }
            Item::Enum(enum_def) => {
                // The lowerer takes `fields.first()` and the payload struct has one
                // slot per variant, so a second payload field was silently dropped.
                // Saying so beats lowering half a variant.
                for variant in &enum_def.variants {
                    if let Some(fields) = &variant.fields {
                        if fields.len() > 1 {
                            self.diagnostics.push(
                                Diagnostic::error(format!(
                                    "variant `{}.{}` has {} payload fields; NOVA lowers one payload per variant",
                                    enum_def.name,
                                    variant.name,
                                    fields.len()
                                ))
                                .with_span(variant.span),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Check function body
    fn check_function(&mut self, func: &Function) {
        self.moved.clear();
        self.symbol_table.enter_scope(); // Function scope
        
        // Add parameters to symbol table
        for param in &func.params {
            let symbol = Symbol::new(param.name.clone(), SymbolKind::Parameter, param.span);
            let _ = self.symbol_table.insert(symbol);
        }

        self.return_context.push(ReturnContext {
            name: func.name.clone(),
            typ: func
                .return_type
                .as_ref()
                .map(|t| type_from_name(&crate::lowerer::type_display(t))),
            span: func.span,
            generics: func.generics.clone(),
        });
        self.type_scopes.push(
            func.params
                .iter()
                .map(|param| {
                    (
                        param.name.clone(),
                        type_from_name(&crate::lowerer::type_display(&param.typ)),
                    )
                })
                .collect(),
        );
        
        // Check function body
        if let Some(block) = &func.body {
            self.check_block(block);
            if let Some(final_expr) = &block.final_expr {
                self.check_tail_value(func, final_expr);
            }
            self.check_missing_return(func, block);
        }

        self.type_scopes.pop();
        self.return_context.pop();
        if let Some(_) = self.symbol_table.exit_scope() {}
    }

    /// Check a block statement
    /// Check a block in its own scope.
    ///
    /// A block is a scope: two `while` loops in one function may each declare `let line`, and a
    /// name declared inside a block is not visible after it. This used to check the statements
    /// in the *enclosing* scope, so the first loop's `line` leaked into the second — invisible
    /// while duplicate declarations were discarded, and a false positive the moment they were
    /// reported. It was also a real resolution bug: a block's local could shadow a function's
    /// variable for the rest of the function.
    fn check_block(&mut self, block: &nova_common::Block) {
        self.symbol_table.enter_scope();
        for stmt in &block.statements {
            self.check_statement(stmt);
        }

        // Check final expression (tail expr)
        if let Some(expr) = &block.final_expr {
            self.check_expr(expr);
        }
        if let Some(_) = self.symbol_table.exit_scope() {}
    }

    /// Check a statement
    fn check_statement(&mut self, stmt: &nova_common::Statement) {
        match stmt {
            // A local `const` is visible to the statements after it.
            nova_common::Statement::Item(nova_common::Item::Const(const_def)) => {
                let symbol =
                    Symbol::new(const_def.name.clone(), SymbolKind::Const, const_def.span);
                let _ = self.symbol_table.insert(symbol);
                if let Some(scope) = self.type_scopes.last_mut() {
                    if let Some(typ) = const_def.typ.as_ref().map(|t| type_from_name(&crate::lowerer::type_display(t))) {
                        scope.insert(const_def.name.clone(), typ);
                    }
                }
                self.check_expr(&const_def.value);
            }
            nova_common::Statement::Let(let_stmt) => {
                // Add every name the pattern binds to the symbol table.
                let mut names = Vec::new();
                collect_pattern_names(&let_stmt.pattern, &mut names);
                // The declared type if there is one, otherwise the initialiser's. Without this
                // every binding had `typ: None`, and any rule about a binding's type — the move
                // rule of ADR 0017 first among them — could never fire.
                let binding_type = match &let_stmt.typ {
                    Some(annotation) => {
                        Some(type_from_name(&crate::lowerer::type_display(annotation)))
                    }
                    None => let_stmt
                        .init
                        .as_ref()
                        .and_then(|init_expr| self.infer_expr_type(init_expr)),
                };
                for ident_name in &names {
                    let mut symbol =
                        Symbol::new(ident_name.clone(), SymbolKind::Variable, let_stmt.span);
                    symbol.typ = binding_type.as_ref().map(Self::to_common);
                    symbol.is_mut = let_stmt.is_mut;
                    let _ = self.symbol_table.insert(symbol);
                }
                // The analyser keeps a second, type-only environment and `lookup_variable_type`
                // reads *that* — so recording the type on the symbol alone changed nothing.
                if let Some(typ) = binding_type.clone() {
                    if let Some(scope) = self.type_scopes.last_mut() {
                        for ident_name in &names {
                            scope.insert(ident_name.clone(), typ.clone());
                        }
                    }
                }

                // Check initialization expression
                if let Some(init_expr) = &let_stmt.init {
                    self.check_expr(init_expr);
                    // `let t = s` is the same giving-away as `t = s`: a second name for one
                    // buffer. Reported the same way, so the rule is one rule.
                    self.mark_moved_value(init_expr);
                }

                // Record the binding's type so later expressions can be inferred.
                let declared = let_stmt.typ.as_ref().map(|t| type_from_name(&crate::lowerer::type_display(t)));
                let binding = declared.or_else(|| {
                    let_stmt
                        .init
                        .as_ref()
                        .and_then(|expr| self.infer_expr_type(expr))
                });
                match &let_stmt.pattern {
                    nova_common::Pattern::Tuple(patterns) => {
                        // Element types come from the initialiser's tuple type.
                        let element_types = match &binding {
                            Some(Type::Tuple(types)) => types.clone(),
                            _ => Vec::new(),
                        };
                        for (index, pattern) in patterns.iter().enumerate() {
                            let nova_common::Pattern::Identifier(ident_name) = pattern else {
                                continue;
                            };
                            if let (Some(scope), Some(typ)) =
                                (self.type_scopes.last_mut(), element_types.get(index).cloned())
                            {
                                scope.insert(ident_name.clone(), typ);
                            }
                        }
                    }
                    nova_common::Pattern::Identifier(ident_name) => {
                        if let (Some(scope), Some(typ)) = (self.type_scopes.last_mut(), binding) {
                            scope.insert(ident_name.clone(), typ);
                        }
                    }
                    _ => {}
                }
            }
            nova_common::Statement::Expr(expr) => {
                self.check_expr(expr);
            }
            nova_common::Statement::Item(item) => {
                self.check_item(item);
            }
        }
    }

    /// Check an expression
    fn check_expr(&mut self, expr: &nova_common::Expr) {
        match expr {
            nova_common::Expr::Spanned(inner, span) => {
                // An identifier under a span reports with that span so editors can
                // point at the exact name instead of the enclosing expression.
                if let nova_common::Expr::Identifier(name) = inner.as_ref() {
                    self.check_identifier(name, Some(*span));
                } else if let nova_common::Expr::Call(func, args) = inner.as_ref() {
                    // A qualified call is checked here too: the parser wraps every expression in
                    // `Spanned`, so the unwrapped arm below is not the one that runs.
                    if let nova_common::Expr::Field(object, name) = func.unspanned() {
                        if let nova_common::Expr::Identifier(module) = object.unspanned() {
                            if self.imported_modules.contains(module) {
                                let outer = self.current_span.replace(*span);
                                // Not `check_identifier`: the bare name is ambiguous by
                                // definition here, and the whole point of the qualified form is
                                // that it is not (ADR 0019).
                                self.check_qualified_name(module, name, Some(*span));
                                for arg in args {
                                    self.check_expr(arg);
                                }
                                self.current_span = outer;
                                let qualified = nova_common::Expr::Identifier(format!(
                                    "{module}::{name}"
                                ));
                                self.check_call_arguments(&qualified, args, Some(*span));
                                return;
                            }
                        }
                    }
                    let outer = self.current_span.replace(*span);
                    self.check_expr(func);
                    for arg in args {
                        self.check_expr(arg);
                    }
                    self.current_span = outer;
                    self.check_call_arguments(func, args, Some(*span));
                } else {
                    let outer = self.current_span.replace(*span);
                    self.check_expr(inner);
                    self.current_span = outer;
                }
            }
            nova_common::Expr::Literal(_lit) => {
                // Literals are always valid
            }
            nova_common::Expr::Binary(left, _op, right) => {
                self.check_expr(left);
                self.check_expr(right);
            }
            nova_common::Expr::Unary(_op, expr_inner) => {
                self.check_expr(expr_inner);
            }
            nova_common::Expr::Identifier(name) => {
                self.check_identifier(name, None);
            }
            nova_common::Expr::Call(func, args) => {
                // `math.log(x)` — the head names a module, so this is a qualified call, not a
                // method or a field. Checked against the *function's* signature, and the module
                // name is not looked up as a variable (ADR 0018).
                if let nova_common::Expr::Field(object, name) = func.unspanned() {
                    if let nova_common::Expr::Identifier(module) = object.unspanned() {
                        if self.imported_modules.contains(module) {
                            self.check_qualified_name(module, name, self.current_span);
                            for arg in args {
                                self.check_expr(arg);
                            }
                            let qualified = nova_common::Expr::Identifier(format!(
                                "{module}::{name}"
                            ));
                            self.check_call_arguments(&qualified, args, None);
                            return;
                        }
                    }
                }
                self.check_expr(func);
                for arg in args {
                    self.check_expr(arg);
                }
                self.check_call_arguments(func, args, None);
            }
            nova_common::Expr::Field(object, _field) => {
                self.check_expr(object);
            }
            nova_common::Expr::Index(array, index) => {
                self.check_expr(array);
                self.check_expr(index);
            }
            nova_common::Expr::Range(start, end) => {
                self.check_expr(start);
                self.check_expr(end);
            }
            nova_common::Expr::If(condition, then_branch, else_branch) => {
                self.check_expr(condition);
                self.check_block(then_branch);
                if let Some(else_block) = else_branch {
                    self.check_block(else_block);
                }
            }
            nova_common::Expr::Match(scrutinee, arms) => {
                self.check_expr(scrutinee);
                for arm in arms {
                    // A payload pattern binds its variant's value for the arm.
                    let binding = match &arm.pattern {
                        nova_common::Pattern::EnumVariant(_, _, Some(inner)) => {
                            match inner.as_ref() {
                                nova_common::Pattern::Identifier(name) if name != "_" => {
                                    Some(name.clone())
                                }
                                _ => None,
                            }
                        }
                        // `x if x > 10 => …` binds the scrutinee for the arm.
                        nova_common::Pattern::Identifier(name) if name != "_" => {
                            Some(name.clone())
                        }
                        _ => None,
                    };
                    if let Some(name) = &binding {
                        let symbol = Symbol::new(
                            name.clone(),
                            SymbolKind::Variable,
                            nova_common::Span::default(),
                        );
                        let _ = self.symbol_table.insert(symbol);
                        let mut scope = HashMap::new();
                        let binding_type = match &arm.pattern {
                            nova_common::Pattern::Identifier(_) => self
                                .infer_expr_type(scrutinee)
                                .unwrap_or(Type::Int),
                            _ => Type::Int,
                        };
                        scope.insert(name.clone(), binding_type);
                        self.type_scopes.push(scope);
                    }

                    self.check_expr(&arm.body);
                    if let Some(guard) = &arm.guard {
                        self.check_expr(guard);
                    }
                    if binding.is_some() {
                        self.type_scopes.pop();
                    }
                }
            }
            nova_common::Expr::While(condition, body) => {
                self.check_expr(condition);
                self.check_block(body);
            }
            nova_common::Expr::Loop(body) => {
                self.check_block(body);
            }
            nova_common::Expr::For(pattern, iterable, body) => {
                self.check_expr(iterable);
                // Enter the loop's scope *first*: the loop variable belongs to the loop, and
                // declaring it outside put one `j` per loop into the function's scope, so a
                // second loop collided with the first.
                self.symbol_table.enter_scope();
                
                // Add loop variable(s) to symbol table
                self.add_pattern_to_scope(pattern);
                
                // Check loop body
                self.check_block(body);
                
                // Exit the loop scope
                if let Some(_) = self.symbol_table.exit_scope() {}
            }
            nova_common::Expr::Block(block) => {
                self.check_block(block);
            }
            nova_common::Expr::Return(expr_opt) => {
                if let Some(expr_inner) = expr_opt {
                    self.check_expr(expr_inner);
                }
                self.check_return_value(expr_opt.as_deref());
            }
            nova_common::Expr::Break => {}
            nova_common::Expr::Continue => {}
            nova_common::Expr::Assign(target, value) => {
                self.check_expr(target);
                self.check_expr(value);
                // Assigning a non-`Copy` value gives it away, exactly as passing it does. This
                // was the gap ADR 0017 recorded: `x = f(y)` moved nothing, so a rule that reads
                // "using a moved value is a warning" was narrower than it claimed.
                self.mark_moved_value(value);
            }
            nova_common::Expr::Cast(expr_inner, _type_expr) => {
                self.check_expr(expr_inner);
            }
            nova_common::Expr::Path(_path_parts) => {
                // Check path resolution
            }
            nova_common::Expr::StructLiteral(_name, fields) => {
                for (_field, value) in fields {
                    if let Some(value) = value {
                        self.check_expr(value);
                    }
                }
            }
            nova_common::Expr::Tuple(items) => {
                for item in items {
                    self.check_expr(item);
                }
            }
            nova_common::Expr::Array(items) => {
                for item in items {
                    self.check_expr(item);
                }
            }
            nova_common::Expr::Closure(params, body) => {
                self.symbol_table.enter_scope();
                for (name, _typ) in params {
                    let symbol = Symbol::new(name.clone(), SymbolKind::Parameter, Span::default());
                    let _ = self.symbol_table.insert(symbol);
                }
                self.check_expr(body);
                if let Some(_) = self.symbol_table.exit_scope() {}
            }
        }
    }

    /// Check that an identifier resolves, reporting the name's span when known.
    /// Check `module::name`, the form a qualified call resolves to.
    fn check_qualified_name(&mut self, module: &str, name: &str, span: Option<Span>) {
        if self.signatures.contains_key(&format!("{module}::{name}")) {
            return;
        }
        let mut diag = Diagnostic::error(format!("`{module}` does not declare `{name}`"))
            .with_code("E0002")
            .with_help("check the module name and the function name");
        if let Some(span) = span.or(self.current_span) {
            diag = diag.with_span(span);
        }
        self.diagnostics.push(diag);
    }

    fn check_identifier(&mut self, name: &str, span: Option<Span>) {
        // `__builtin_*` names and the built-in `Option` constructors are
        // declared by the compiler, not the program.
        if name.starts_with("__builtin_") || name == "Some" || name == "None" {
            return;
        }
        if let Some(modules) = self.ambiguous.get(name).cloned() {
            // Legal to import, illegal to use unqualified: two modules declare it and NOVA has
            // one flat namespace (ADR 0019). The message names both and both qualified forms,
            // because the fix is one keystroke and the alternative is renaming someone else's
            // library.
            let qualified: Vec<String> = modules
                .iter()
                .map(|module| format!("`{module}.{name}`"))
                .collect();
            let mut diag = Diagnostic::error(format!(
                "`{name}` is declared by {} and {} — write which one you mean",
                modules[0], modules[1]
            ))
            .with_code("E0002")
            .with_help(format!("use {} instead of `{name}`", qualified.join(" or ")));
            if let Some(span) = span.or(self.current_span) {
                diag = diag.with_span(span);
            }
            self.diagnostics.push(diag);
            return;
        }
        if self.symbol_table.lookup(name).is_some() {
            if self.moved.contains(name) {
                // ADR 0017 step 5 is **not** done. Enforcing this makes the standard library
                // fail to build: measured, a program that imports `core`, `io` and `text` gets
                // `semantic analysis failed inside an imported module`. The corpus's own code
                // trips the rule 3 times; our own library trips it more often than that, and a
                // rule that rejects the library it ships with is not enforceable yet.
                let mut diag = Diagnostic::warning(format!(
                    "`{name}` was assigned to another binding, and is used again here"
                ))
                .with_code("E0010")
                .with_help(
                    "assigning a value that owns a buffer gives it away; `clone` it first, or \
                     use the new binding. Passing one to a function does **not** count: a NOVA \
                     `String` is a shared pointer, and the caller's variable stays valid",
                );
                // A warning with no span cannot be attributed to a file, and an unattributed
                // warning cannot be filtered out of an imported module — measured: 25 of the
                // corpus's 28 arrived with no span and were therefore all shown. Falling back to
                // the enclosing expression's span is what makes the suppression work.
                if let Some(span) = span.or(self.current_span) {
                    diag = diag.with_span(span);
                }
                self.diagnostics.push(diag);
            }
            return;
        }

        // Three ways a name is legitimately absent, and the help names all of them. It used to
        // offer only the first, so `panic` without `use core;` — which is a *standard-library*
        // function, not a typo — was told to "declare `panic` first". The import hint is generic
        // on purpose: naming the module would mean a table of stdlib exports in the compiler,
        // which is a second copy of the stdlib.
        let mut diag = Diagnostic::error(format!("undefined name `{name}`"))
            .with_code("E0002")
            .with_help(format!(
                "declare `{name}` first (`let {name} = ...` or `fn {name}(...)`), import the module \
                 that defines it (`use core;`, `use io;`, `use math;`, `use text;`), or check the \
                 spelling"
            ));
        if let Some(span) = span.or(self.current_span) {
            diag = diag.with_span(span);
        }
        self.diagnostics.push(diag);
    }

    /// Check a call's arity and argument types against the callee's signature.
    ///
    /// Only user functions have signatures - builtins (`print`, `println`,
    /// `panic`) do not - and an argument whose type is unknown is not guessed at.
    fn check_call_arguments(
        &mut self,
        callee: &nova_common::Expr,
        args: &[nova_common::Expr],
        call_span: Option<Span>,
    ) {
        let nova_common::Expr::Identifier(name) = callee.unspanned() else {
            return;
        };
        // `clone` is a builtin whose answer depends on the argument's type. Checked here, at
        // compile time, because the alternative is a runtime trap — and a trap on a type that
        // looks cloneable is worse than a diagnostic saying it is not.
        if name == "clone" {
            if let Some(argument) = args.first() {
                let cloneable = self
                    .infer_expr_type(argument)
                    .map(|type_| match &type_ {
                        Type::String => true,
                        // A `[int]` copies its buffer; a `[String]` would share the strings.
                        Type::Array(element) => matches!(element.as_ref(), Type::Int),
                        // A struct copies field by field, and only when every field is `Copy`:
                        // a copy of a struct holding a `String` would share the string.
                        Type::Struct(name) => self
                            .struct_fields
                            .get(name)
                            .map(|fields| fields.values().all(Self::is_copy))
                            .unwrap_or(false),
                        _ => false,
                    })
                    .unwrap_or(true);
                if !cloneable {
                    let mut diag = Diagnostic::error(
                        "`clone` cannot copy this type: a copy would share what the move rule \
                         protects",
                    )
                    .with_code("E0308")
                    .with_help(
                        "`clone` copies a `String`, a `[int]`, and a struct whose fields are all \
                         scalars. Anything holding a `String`, an array or a closure would share \
                         it — copy the parts yourself, or restructure so the value is not reused",
                    );
                    if let Some(span) = call_span.or(self.current_span) {
                        diag = diag.with_span(span);
                    }
                    self.diagnostics.push(diag);
                }
            }
            return;
        }
        // Builtins are declared by the compiler with no user-visible signature;
        // checking them against one would only produce false errors.
        if name.starts_with("__builtin_") || name == "Some" {
            return;
        }
        // A call through a *value* — a closure held in a local or a parameter — has no entry in
        // `signatures`, so it used to fall out here with nothing checked. That is how a float
        // argument reached an `int` closure parameter and the C backend truncated it silently.
        if !self.signatures.contains_key(name) {
            if let Some(Type::Function { params, .. }) = self.lookup_variable_type(name) {
                for (index, (arg, expected)) in args.iter().zip(params.iter()).enumerate() {
                    let Some(found) = self.infer_expr_type(arg) else {
                        continue;
                    };
                    if !self.types_compatible(&found, expected) {
                        let mut diagnostic = Diagnostic::error(format!(
                            "argument {} of `{}` is `{}`, but the closure's parameter is `{}`",
                            index + 1,
                            name,
                            found,
                            expected
                        ))
                        .with_code("E0308")
                        .with_help(
                            "a closure's parameter type comes from its annotation — write \
                             `|x: float| ...` — because an unannotated parameter is typed `int`, \
                             and a float argument to it truncates",
                        );
                        if let Some(span) = span_of(arg).or(call_span) {
                            diagnostic = diagnostic.with_span(span);
                        }
                        self.diagnostics.push(diagnostic);
                    }
                }
            }
            return;
        }
        let Some(signature) = self.signatures.get(name).cloned() else {
            return;
        };
        let span = call_span.or_else(|| self.return_context.last().map(|context| context.span));

        if args.len() != signature.params.len() {
            let mut diagnostic = Diagnostic::error(format!(
                "function `{}` takes {} argument{}, but {} {} given",
                name,
                signature.params.len(),
                if signature.params.len() == 1 { "" } else { "s" },
                args.len(),
                if args.len() == 1 { "was" } else { "were" },
            ))
            .with_code("E0061")
            .with_help(format!(
                "`{}` expects ({})",
                name,
                signature
                    .params
                    .iter()
                    .map(|typ| typ.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            if let Some(span) = span {
                diagnostic = diagnostic.with_span(span);
            }
            self.diagnostics.push(diagnostic);
            return;
        }

        // Generic parameters are substituted when the function is instantiated,
        // which sema does not do yet; only the arity is enforced here.
        if !signature.generics.is_empty() {
            return;
        }

        for (index, (arg, expected)) in args.iter().zip(signature.params.iter()).enumerate() {
            let Some(found) = self.infer_expr_type(arg) else {
                continue;
            };
            if !self.types_compatible(&found, expected) {
                let mut diagnostic = Diagnostic::error(format!(
                    "argument {} of `{}` is `{}`, but the parameter is `{}`",
                    index + 1,
                    name,
                    found,
                    expected
                ))
                .with_code("E0308");
                if let Some(span) = span_of(arg).or(call_span) {
                    diagnostic = diagnostic.with_span(span);
                }
                self.diagnostics.push(diagnostic);
            }
        }
    }

    /// The type recorded for a local variable or parameter, if any.
    fn lookup_variable_type(&self, name: &str) -> Option<Type> {
        self.type_scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).cloned())
    }

    /// Check a `return` expression against the enclosing function's declared
    /// return type.
    fn check_return_value(&mut self, value: Option<&nova_common::Expr>) {
        let Some(context) = self.return_context.last().cloned() else {
            return;
        };

        // `-> T` cannot be compared until T is instantiated.
        if let Some(Type::Struct(name)) = &context.typ {
            if context.generics.iter().any(|generic| generic == name) {
                return;
            }
        }

        match (&context.typ, value) {
            // A `!` function cannot return, so no value can be wrong here.
            (Some(Type::Never), _) => {}
            (Some(expected), Some(expr)) => {
                if matches!(expected, Type::Unit) {
                    self.diagnostics.push(
                        Diagnostic::error(format!(
                            "function `{}` returns nothing, but this `return` gives a value",
                            context.name
                        ))
                        .with_span(context.span),
                    );
                    return;
                }
                // Unknown expression types are not guessed at: silence beats a
                // false error while inference is partial.
                if let Some(found) = self.infer_expr_type(expr) {
                    if !self.types_compatible(&found, expected) {
                        self.diagnostics.push(
                            Diagnostic::error(format!(
                                "function `{}` returns `{}`, but this return value is `{}`",
                                context.name, expected, found
                            ))
                            .with_code("E0308")
                            .with_span(span_of(expr).unwrap_or(context.span))
                            .with_help(format!(
                                "return a `{}` value, or change the declared return type",
                                expected
                            )),
                        );
                    }
                }
            }
            (Some(expected), None) => {
                if !matches!(expected, Type::Unit) {
                    self.diagnostics.push(
                        Diagnostic::error(format!(
                            "function `{}` returns `{}`, but this `return` has no value",
                            context.name, expected
                        ))
                        .with_code("E0308")
                        .with_span(context.span),
                    );
                }
            }
            (None, Some(_)) => {
                self.diagnostics.push(
                    Diagnostic::error(format!(
                        "function `{}` has no return type, but this `return` gives a value",
                        context.name
                    ))
                    .with_span(context.span),
                );
            }
            (None, None) => {}
        }
    }

    /// Check a function whose value is produced by a trailing expression
    /// (`fn f() -> int { 1 }`).
    fn check_tail_value(&mut self, func: &Function, expr: &nova_common::Expr) {
        let Some(expected) = func.return_type.as_ref().map(|t| type_from_name(&crate::lowerer::type_display(t))) else {
            return;
        };
        if matches!(expected, Type::Unit | Type::Never) {
            return;
        }
        if let Some(found) = self.infer_expr_type(expr) {
            if !self.types_compatible(&found, &expected) {
                self.diagnostics.push(
                    Diagnostic::error(format!(
                        "function `{}` returns `{}`, but its final expression is `{}`",
                        func.name, expected, found
                    ))
                    .with_code("E0308")
                    .with_span(span_of(expr).unwrap_or(func.span)),
                );
            }
        }
    }

    /// Flag a function that must produce a value but cannot: it declares a
    /// non-unit return type and has no `return`, no tail expression and no
    /// diverging loop at the end. Conservative: a conditional `return` counts.
    fn check_missing_return(&mut self, func: &Function, block: &nova_common::Block) {
        // A generic function's body is checked per instantiation, which sema
        // does not do; do not claim it must return every path.
        if !func.generics.is_empty() {
            return;
        }
        let Some(expected) = func.return_type.as_ref().map(|t| type_from_name(&crate::lowerer::type_display(t))) else {
            return;
        };
        if matches!(expected, Type::Unit | Type::Never) || block.final_expr.is_some() {
            return;
        }
        if block_contains_return(block) || ends_with_loop(block) {
            return;
        }
        self.diagnostics.push(
            Diagnostic::error(format!(
                "function `{}` returns `{}`, but its body has no `return` and no final expression",
                func.name, expected
            ))
            .with_code("E0308")
            .with_span(func.span),
        );
    }

    /// Types are compatible when they match structurally or the found type may
    /// be coerced (the only coercion today is `int` -> `float`).
    fn types_compatible(&self, found: &Type, expected: &Type) -> bool {
        // A reference parameter accepts its target type; mutability is not
        // enforced yet. Array-ish spellings (`Array`, `[T]`, `&mut [T]`) are one
        // family, because arrays carry their own runtime representation.
        if let Type::Ref { target, .. } = expected {
            return self.types_compatible(found, target);
        }
        if is_array_like(found) && is_array_like(expected) {
            return true;
        }
        let checker = checker::TypeChecker::new();
        checker.structural_eq(found, expected) || checker.can_coerce(found, expected)
    }

    /// The type of an expression, where it is cheap to know. `None` means
    /// "not known", never "no type".
    fn infer_expr_type(&mut self, expr: &nova_common::Expr) -> Option<Type> {
        use nova_common::{BinOp, Expr, Literal, UnOp};

        match expr {
            Expr::Spanned(inner, _) => self.infer_expr_type(inner),
            Expr::Literal(lit) => Some(match lit {
                Literal::Integer(_) => Type::Int,
                Literal::Float(_) => Type::Float,
                Literal::Bool(_) => Type::Bool,
                Literal::String(_) => Type::String,
                Literal::Char(_) => Type::Char,
            }),
            Expr::Identifier(name) => self.lookup_variable_type(name),
            Expr::Binary(left, op, right) => match op {
                BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
                | BinOp::And | BinOp::Or => Some(Type::Bool),
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                    match (self.infer_expr_type(left), self.infer_expr_type(right)) {
                        (Some(Type::Float), _) | (_, Some(Type::Float)) => Some(Type::Float),
                        (Some(Type::Int), Some(Type::Int)) => Some(Type::Int),
                        _ => None,
                    }
                }
                _ => None,
            },
            Expr::Unary(op, inner) => match op {
                UnOp::Not => Some(Type::Bool),
                UnOp::Neg => self.infer_expr_type(inner),
                _ => None,
            },
            // The callee is a primary expression and carries its own span, so it is
            // matched unspanned.
            Expr::Call(callee, _args) => match callee.unspanned() {
                Expr::Identifier(name) if name == "Some" => None,
                Expr::Identifier(name) => {
                    if let Some(builtin) = builtin_return_type(name) {
                        Some(builtin)
                    } else {
                        self.signatures.get(name).and_then(|signature| {
                            if signature.generics.is_empty() {
                                signature.return_type.clone()
                            } else {
                                None
                            }
                        })
                    }
                }
                _ => None,
            },
            // An array literal's type is its first element's. `[]` has no element to ask, and
            // answers `None` — the lowerer takes the element type from the parameter, and this
            // is not a second implementation of that.
            // A closure's type: the parameter types it declares, and the type its body produces.
            // Without this arm a closure expression had no type, so `let f = |x| ...` left `f`
            // untyped and a call through it could not be checked at all.
            Expr::Closure(params, body) => {
                // A parameter with no annotation makes the closure's type **unknown**, not `int`.
                //
                // The lowerer defaults such a parameter to `int` so codegen has something to emit;
                // here that default is wrong, and saying so was the whole of the first attempt's
                // failure: `stdlib`'s `compose<A, B, C>` returns `fn(A) -> C` and its body is
                // `|x| f(g(x))`, so a closure typed `fn(int) -> int` was reported as not matching
                // its own declared return type — in all four modules at once.
                //
                // Unknown is the honest answer, and it is also the useful one: a fully annotated
                // closure gets a type, so a call through it can be checked, and an unannotated one
                // is left alone exactly as it was before.
                let mut parameters = Vec::with_capacity(params.len());
                let mut unannotated: Vec<&str> = Vec::new();
                for (name, annotation) in params {
                    let Some(annotation) = annotation else {
                        // A parameter used against a float literal is a float — the same rule the
                        // lowerer applies, from `nova_common::ast`, so the two cannot disagree.
                        if nova_common::ast::parameter_is_used_as_float(name, body) {
                            parameters.push(Type::Float);
                            continue;
                        }
                        unannotated.push(name);
                        continue;
                    };
                    parameters.push(type_from_name(&crate::lowerer::type_display(annotation)));
                }
                if !unannotated.is_empty() {
                    // The closure has no type, so a call through it is unchecked — and the lowerer
                    // types the parameter `int`, so a float argument is truncated in silence.
                    //
                    // A body that is float is the one case where that silence is certainly wrong:
                    // `|x| x * 2.5` cannot mean an `int` parameter. It is refused rather than
                    // inferred, because inferring here would have to reach the lowerer too, and a
                    // rule in one place and not the other is how the four-answers table happened.
                    let body_is_float = matches!(self.infer_expr_type(body), Some(Type::Float));
                    if body_is_float {
                        let names = unannotated.join("`, `");
                        let mut diagnostic = Diagnostic::error(format!(
                            "closure parameter `{names}` has no type, and the body is a `float`"
                        ))
                        .with_code("E0308")
                        .with_help(
                            "write `|x: float| ...`: an unannotated parameter is typed `int`, and \
                             a float argument to it truncates",
                        );
                        if let Some(span) = self.current_span {
                            diagnostic = diagnostic.with_span(span);
                        }
                        self.diagnostics.push(diagnostic);
                    }
                    return None;
                }
                // The parameters have to be in scope for the body's type to be knowable: `|x: int|
                // x * 2` is `int` only if `x` is an `int` *here*. Without this the body was
                // untyped, the closure came back as `None`, and the call-site check had nothing to
                // compare against — which is why the check appeared not to fire.
                let mut scope: HashMap<String, Type> = HashMap::new();
                for ((name, _), typ) in params.iter().zip(parameters.iter()) {
                    scope.insert(name.clone(), typ.clone());
                }
                self.type_scopes.push(scope);
                let return_type = self.infer_expr_type(body);
                self.type_scopes.pop();
                let return_type = return_type?;
                Some(Type::Function {
                    params: parameters,
                    return_type: Box::new(return_type),
                })
            }
            Expr::Array(items) => {
                let first = items.first()?;
                let element = self.infer_expr_type(first)?;
                Some(Type::Array(Box::new(element)))
            }
            Expr::Tuple(items) => {
                let types: Option<Vec<Type>> =
                    items.iter().map(|item| self.infer_expr_type(item)).collect();
                types.map(Type::Tuple)
            }
            Expr::If(_, then_block, _else_block) => then_block
                .final_expr
                .as_ref()
                .and_then(|e| self.infer_expr_type(e)),
            Expr::Block(block) => block
                .final_expr
                .as_ref()
                .and_then(|e| self.infer_expr_type(e)),
            Expr::Cast(_inner, ty) => Some(type_from_name(&crate::lowerer::type_display(ty))),
            Expr::StructLiteral(name, _) => Some(Type::Struct(name.clone())),
            Expr::Field(object, field) => match self.infer_expr_type(object) {
                Some(Type::Struct(name)) => self
                    .struct_fields
                    .get(&name)
                    .and_then(|fields| fields.get(field).cloned()),
                _ => None,
            },
            _ => None,
        }
    }

    /// Resolve use declaration
    fn resolve_use_decl(&mut self, use_decl: &UseDecl) {
        // The declarations themselves arrive merged (see `modules.rs`); what the analyser needs is
        // the *names*, so a dotted call can be told apart from a field access (ADR 0018).
        if let Some(name) = use_decl.path.first() {
            self.imported_modules.insert(name.clone());
        }
    }

    /// Check impl block
    fn check_impl_block(&mut self, impl_block: &ImplBlock) {
        // Validate that the type being implemented exists
        if self.symbol_table.lookup(&impl_block.type_name).is_none() {
            self.diagnostics.push(nova_common::Diagnostic::error(
                format!("Cannot implement methods on undefined type '{}'", impl_block.type_name),
            ).with_span(impl_block.span));
            return;
        }
        
        // Check each method in the impl block
        for method in &impl_block.methods {
            // `self` is a parameter, and `check_function` declares every parameter inside the
            // method's own scope. Declaring it here as well put one `self` per method into the
            // *impl block's* scope, so a second method collided with the first — invisible
            // while duplicates were discarded, and a false positive the moment they were not.
            
            // Check the method body
            self.check_function(method);
            
            // Remove self from scope after checking the method (exit function scope handles this)
        }
    }
    
    /// Add pattern bindings to current scope
    fn add_pattern_to_scope(&mut self, pattern: &nova_common::Pattern) {
        match pattern {
            nova_common::Pattern::Identifier(name) => {
                let symbol = Symbol::new(name.clone(), SymbolKind::Variable, Span::default());
                let _ = self.symbol_table.insert(symbol);
            }
            nova_common::Pattern::Tuple(patterns) => {
                for p in patterns {
                    self.add_pattern_to_scope(p);
                }
            }
            nova_common::Pattern::Struct(_, field_patterns) => {
                for (_, p) in field_patterns {
                    self.add_pattern_to_scope(p);
                }
            }
            nova_common::Pattern::EnumVariant(_, _, pattern_opt) => {
                if let Some(p) = pattern_opt {
                    self.add_pattern_to_scope(p);
                }
            }
            nova_common::Pattern::Path(_) => {
                // A qualified variant path binds nothing.
            }
            nova_common::Pattern::Wildcard | 
            nova_common::Pattern::Literal(_) => {
                // These patterns don't introduce new bindings
            }
        }
    }
}

/// A declared type name as the analyzer's `Type`. Unknown names become
/// `Struct(name)`, so two mentions of the same name still compare equal.
/// Return type of a compiler-declared `__builtin_*` function, when it is one.
/// `None` also covers builtins whose result type depends on the argument.
/// True for the spellings that name an array: `Array`, `[T]` and references to
/// either.
/// Names bound by a pattern, including tuple elements.
fn collect_pattern_names(pattern: &nova_common::Pattern, names: &mut Vec<String>) {
    match pattern {
        nova_common::Pattern::Identifier(name) if name != "_" => names.push(name.clone()),
        nova_common::Pattern::Tuple(patterns) => {
            for pattern in patterns {
                collect_pattern_names(pattern, names);
            }
        }
        _ => {}
    }
}

fn is_array_like(typ: &Type) -> bool {
    match typ {
        Type::Array(_) | Type::Slice(_) => true,
        Type::Ref { target, .. } => is_array_like(target),
        Type::Struct(name) => {
            name.eq_ignore_ascii_case("array") || name.contains('[') || name.starts_with("Array")
        }
        _ => false,
    }
}

/// The declared result type of a `__builtin_*`, or `None` for one whose type depends on
/// its argument.
///
/// `pub(crate)` because the lowerer needs the same answer: `Some(__builtin_parse_float(s))`
/// takes its payload type from this call, and without it the payload defaulted to `int`
/// and the program returned an `Option_int` where `Option_float` was declared. Two tables
/// would drift.
pub(crate) fn builtin_return_type(name: &str) -> Option<Type> {
    Some(match name {
        "__builtin_panic" | "__builtin_exit" => Type::Never,
        "__builtin_print" | "__builtin_println" => Type::Unit,
        "__builtin_strlen" | "__builtin_strcmp" | "__builtin_array_len" => Type::Int,
        "__builtin_typeof" | "__builtin_tostring" | "__builtin_strcat" | "__builtin_substr" => {
            Type::String
        }
        // Floating-point maths: the C library functions, under names the compiler
        // can emit. Argument types are not checked for a builtin, so an `int`
        // argument reaches `double` through the one implicit conversion NOVA has.
        "__builtin_sqrt" | "__builtin_cbrt" | "__builtin_sin" | "__builtin_cos"
        | "__builtin_tan" | "__builtin_asin" | "__builtin_acos" | "__builtin_atan"
        | "__builtin_sinh" | "__builtin_cosh" | "__builtin_tanh" | "__builtin_exp"
        | "__builtin_log" | "__builtin_log2" | "__builtin_log10" | "__builtin_floor"
        | "__builtin_ceil" | "__builtin_round" | "__builtin_powf" | "__builtin_atan2"
        | "__builtin_fmod" | "__builtin_remainder" | "__builtin_nan"
        | "__builtin_infinity" | "__builtin_parse_float" => Type::Float,
        "__builtin_gamma" => Type::Float,
        "__builtin_write" => Type::Unit,
        "__builtin_format" => Type::String,
        "__builtin_readline" => Type::String,
        "__builtin_readchar" => Type::Char,
        "__builtin_is_nan" | "__builtin_is_infinite" | "__builtin_is_finite" => Type::Bool,
        "__builtin_parse_int" => Type::Int,
        // Files and the clock. Each answers through `stat` or the OS rather than
        // trapping, so a path that does not exist is `false`.
        "__builtin_file_exists" | "__builtin_is_file" | "__builtin_is_directory"
        | "__builtin_rename_file" | "__builtin_copy_file" | "__builtin_remove_file"
        | "__builtin_delete_file" | "__builtin_mkdir" | "__builtin_rmdir" => Type::Bool,
        "__builtin_file_size" | "__builtin_now" | "__builtin_file_changed"
        | "__builtin_file_modified" | "__builtin_file_accessed" => Type::Int,
        "__builtin_getenv" | "__builtin_cwd" | "__builtin_getcwd" => Type::String,
        "__builtin_chdir" => Type::Bool,
        // Open files. The handle is an index into the runtime's table, not a
        // pointer, so it types as an `int` and compares with `>= 0`.
        "__builtin_fopen" | "__builtin_fclose" | "__builtin_fwrite" | "__builtin_fseek"
        | "__builtin_ftell" | "__builtin_fflush" | "__builtin_fwrite_bytes" => Type::Int,
        "__builtin_fread_line" | "__builtin_fread_all" => Type::String,
        "__builtin_feof" => Type::Bool,
        "__builtin_sleep" => Type::Unit,
        "__builtin_crc32" | "__builtin_terminal_width" | "__builtin_terminal_height" => {
            Type::Int
        }
        "__builtin_base64_encode" | "__builtin_base64_decode" | "__builtin_md5"
        | "__builtin_sha256" | "__builtin_basename" | "__builtin_extension"
        | "__builtin_parent_dir" | "__builtin_join_path" | "__builtin_resolve_path" => {
            Type::String
        }
        "__builtin_clear_screen" | "__builtin_set_cursor" => Type::Unit,
        _ => return None,
    })
}

fn type_from_name(name: &str) -> Type {
    let name = name.trim();
    if name == "!" {
        return Type::Never;
    }
    // `(A, B)` is a tuple type, not a struct whose name happens to start with `(`.
    if let Some(elements) = nova_common::sir::tuple_element_types(name) {
        if elements.is_empty() {
            return Type::Unit;
        }
        return Type::Tuple(elements.iter().map(|element| type_from_name(element)).collect());
    }
    // `fn(A, B) -> C` is a function type.
    if let Some(rest) = name.strip_prefix("fn(") {
        if let Some((params, return_type)) = rest.split_once(") -> ") {
            let params = if params.trim().is_empty() {
                Vec::new()
            } else {
                params.split(',').map(|param| type_from_name(param)).collect()
            };
            return Type::Function {
                params,
                return_type: Box::new(type_from_name(return_type)),
            };
        }
    }
    match name.to_lowercase().as_str() {
        "int" | "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" => Type::Int,
        "float" | "f32" | "f64" => Type::Float,
        "bool" => Type::Bool,
        "string" | "str" => Type::String,
        "char" => Type::Char,
        "unit" | "void" | "()" => Type::Unit,
        _ => Type::Struct(name.to_string()),
    }
}

fn block_contains_return(block: &nova_common::Block) -> bool {
    block.statements.iter().any(stmt_contains_return)
        || block
            .final_expr
            .as_ref()
            .map(|expr| expr_contains_return(expr))
            .unwrap_or(false)
}

fn stmt_contains_return(stmt: &nova_common::Statement) -> bool {
    use nova_common::Statement;
    match stmt {
        Statement::Let(let_stmt) => let_stmt
            .init
            .as_ref()
            .map(|expr| expr_contains_return(expr))
            .unwrap_or(false),
        Statement::Expr(expr) => expr_contains_return(expr),
        Statement::Item(nova_common::Item::Function(func)) => func
            .body
            .as_ref()
            .map(|block| block_contains_return(block))
            .unwrap_or(false),
        Statement::Item(_) => false,
    }
}

fn expr_contains_return(expr: &nova_common::Expr) -> bool {
    use nova_common::Expr;
    match expr {
        Expr::Return(_) => true,
        Expr::Spanned(inner, _) => expr_contains_return(inner),
        Expr::Tuple(items) => items.iter().any(expr_contains_return),
        Expr::StructLiteral(_, fields) => fields
            .iter()
            .any(|(_, value)| value.as_ref().map(expr_contains_return).unwrap_or(false)),
        Expr::Closure(_, body) => expr_contains_return(body),
        Expr::If(_, then_block, else_block) => {
            block_contains_return(then_block)
                || else_block
                    .as_ref()
                    .map(|block| block_contains_return(block))
                    .unwrap_or(false)
        }
        Expr::While(_, body) | Expr::Loop(body) => block_contains_return(body),
        Expr::For(_, _, body) => block_contains_return(body),
        Expr::Block(block) => block_contains_return(block),
        Expr::Match(_, arms) => arms.iter().any(|arm| expr_contains_return(&arm.body)),
        Expr::Binary(left, _, right) => {
            expr_contains_return(left) || expr_contains_return(right)
        }
        Expr::Unary(_, inner) => expr_contains_return(inner),
        Expr::Call(callee, args) => {
            expr_contains_return(callee) || args.iter().any(expr_contains_return)
        }
        Expr::Assign(target, value) => {
            expr_contains_return(target) || expr_contains_return(value)
        }
        Expr::Field(object, _) => expr_contains_return(object),
        Expr::Index(array, index) => {
            expr_contains_return(array) || expr_contains_return(index)
        }
        Expr::Range(start, end) => {
            expr_contains_return(start) || expr_contains_return(end)
        }
        Expr::Cast(inner, _) => expr_contains_return(inner),
        _ => false,
    }
}

/// A trailing `loop` or `while true` diverges, so the body need not return.
fn ends_with_loop(block: &nova_common::Block) -> bool {
    use nova_common::{Expr, Literal, Statement};
    match block.statements.last() {
        Some(Statement::Expr(expr)) => match expr.unspanned() {
            Expr::Loop(_) => true,
            Expr::While(condition, _) => {
                matches!(condition.unspanned(), Expr::Literal(Literal::Bool(true)))
            }
            _ => false,
        },
        _ => false,
    }
}

/// The span of an expression when it has a real one (not the zero span).
fn span_of(expr: &nova_common::Expr) -> Option<Span> {
    let span = expr.span();
    if span == Span::zero() {
        None
    } else {
        Some(span)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unannotated_parameter_with_a_float_body_is_refused() {
        // `|x| x * 2.5` is *inferred* now — the rule reads the float literal on the other side of
        // the multiplication. This test is the case the rule cannot decide: a float body that says
        // nothing about the parameter, which would otherwise be typed `int` and truncate silently.
        let analyzer = analyze(
            "fn main() -> int {\n    let ratio = 2.5;\n    let f = |x| ratio;\n    return 0;\n}\n",
        );
        let messages = messages(&analyzer);
        assert!(
            messages.iter().any(|message| message.contains("has no type, and the body is a `float`")),
            "expected the unannotated float closure to be refused, got {messages:?}"
        );
    }

    #[test]
    fn a_parameter_used_against_a_float_literal_is_inferred_not_refused() {
        // The rule ADR 0024 option A adds: `|x| x * 2.5` says what `x` must be, so it is typed
        // rather than refused — and the lowerer applies the same rule, so codegen agrees.
        let analyzer = analyze(
            "fn main() -> int {\n    let twice = |x| x * 2.5;\n    let y = twice(2.0);\n    return 0;\n}\n",
        );
        let messages = messages(&analyzer);
        assert!(
            !messages.iter().any(|message| message.contains("has no type")),
            "an inferred float parameter should not be refused: {messages:?}"
        );
    }

    #[test]
    fn an_unannotated_parameter_with_an_int_body_is_not_refused() {
        // The guard has to be narrow: `|x| x + 1` is the common closure and means what it says.
        let analyzer = analyze(
            "fn main() -> int {\n    let inc = |x| x + 1;\n    return 0;\n}\n",
        );
        let messages = messages(&analyzer);
        assert!(
            !messages.iter().any(|message| message.contains("has no type")),
            "an int closure should not be refused: {messages:?}"
        );
    }

    #[test]
    fn a_float_argument_to_an_int_closure_parameter_is_refused() {
        // Before a closure had a type, nothing could compare the argument with the parameter, and
        // the C backend truncated the double to reach an `int`.
        let analyzer = analyze(
            "fn main() -> int {\n    let twice = |x: int| x * 2;\n    let y = twice(1.5);\n    return 0;\n}\n",
        );
        let messages = messages(&analyzer);
        assert!(
            messages.iter().any(|message| message.contains("closure's parameter is")),
            "expected a closure argument type error, got {messages:?}"
        );
    }

    #[test]
    fn a_matching_closure_argument_is_not_refused() {
        let analyzer = analyze(
            "fn main() -> int {\n    let twice = |x: float| x * 2.5;\n    let y = twice(1.5);\n    return 0;\n}\n",
        );
        let messages = messages(&analyzer);
        assert!(
            !messages.iter().any(|message| message.contains("closure's parameter is")),
            "a float closure called with a float should not be refused: {messages:?}"
        );
    }

    #[test]
    fn an_unannotated_closure_has_no_type_to_check_against() {
        // `None`, not `fn(int) -> int`: an unannotated parameter tells this compiler nothing, and
        // claiming otherwise made `stdlib`'s `compose` fail to match its own generic return type.
        let analyzer = analyze(
            "fn main() -> int {\n    let f = |x| x;\n    print(f(1));\n    return 0;\n}\n",
        );
        let messages = messages(&analyzer);
        assert!(
            !messages.iter().any(|message| message.contains("closure's parameter is")),
            "an unannotated closure should not be checked: {messages:?}"
        );
    }

    #[test]
    fn a_scalar_is_copy_and_a_string_is_not() {
        // ADR 0017 step 1: the classification the move rule rests on.
        let int = Type::Int;
        let boolean = Type::Bool;
        let string = Type::String;
        let array = Type::Array(Box::new(Type::Int));
        let pair_of_ints = Type::Tuple(vec![Type::Int, Type::Bool]);
        let pair_with_string = Type::Tuple(vec![Type::Int, Type::String]);
        let reference = Type::Ref {
            mutable: true,
            target: Box::new(Type::String),
        };

        assert!(SemanticAnalyzer::is_copy(&int), "a scalar is Copy");
        assert!(SemanticAnalyzer::is_copy(&boolean), "a bool is Copy");
        assert!(!SemanticAnalyzer::is_copy(&string), "a String owns a buffer");
        assert!(!SemanticAnalyzer::is_copy(&array), "an array owns a buffer");
        assert!(SemanticAnalyzer::is_copy(&pair_of_ints), "a tuple of Copy is Copy");
        assert!(
            !SemanticAnalyzer::is_copy(&pair_with_string),
            "a tuple holding a String is not Copy"
        );
        assert!(
            SemanticAnalyzer::is_copy(&reference),
            "a reference is Copy even when it points at a String"
        );
    }

    #[test]
    fn a_block_is_a_scope() {
        // Two loops in one function may each declare `line`: a block is a scope. This used to
        // check block statements in the *enclosing* scope, so the first loop's `line` leaked
        // into the second. Found because the standard library does exactly this.
        let analyzer = analyze(
            "fn f() -> int {\n             let mut i = 0;\n             while i < 2 { let line = i; i = i + 1; }\n             while i < 4 { let line = i; i = i + 1; }\n             0\n             }\n             fn main() -> int { f() }",
        );
        assert!(
            analyzer.diagnostics.is_empty(),
            "each loop body is its own scope: {:?}",
            analyzer.diagnostics.iter().map(|d| d.message.clone()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_duplicate_function_definition_is_rejected() {
        // `SymbolTable::insert` returns the symbol it replaced, and every caller discarded it,
        // so a second definition silently won. Found when a user function named `find` was
        // replaced by the standard library's `find<T>`: the emitted C called the library's
        // signature with the user's arguments.
        let analyzer =
            analyze("fn twice() -> int { 1 }\nfn twice() -> int { 2 }\nfn main() -> int { twice() }");
        assert!(
            !analyzer.diagnostics.is_empty(),
            "a duplicate definition must be a diagnostic"
        );
        let message = analyzer
            .diagnostics
            .iter()
            .map(|d| d.message.clone())
            .collect::<Vec<_>>()
            .join("; ");
        assert!(message.contains("defined twice"), "{message}");
    }

    fn analyze(source: &str) -> SemanticAnalyzer {
        let mut lexer = crate::Lexer::new(source);
        let (tokens, diagnostics) = lexer.tokenize();
        assert!(!diagnostics.has_errors(), "unexpected lexer errors");
        let program = crate::Parser::new(tokens)
            .parse()
            .expect("program should parse");
        let mut analyzer = SemanticAnalyzer::new();
        let _ = analyzer.analyze(&program);
        analyzer
    }

    fn messages(analyzer: &SemanticAnalyzer) -> Vec<String> {
        analyzer.diagnostics.iter().map(|d| d.message.clone()).collect()
    }

    #[test]
    fn test_basic_type_checking() {
        let mut analyzer = SemanticAnalyzer::new();
        assert!(!analyzer.diagnostics.has_errors());
    }

    #[test]
    fn matching_return_types_are_accepted() {
        let analyzer = analyze("fn one() -> int {\n    return 1;\n}\n");
        assert!(!analyzer.diagnostics.has_errors(), "{:?}", messages(&analyzer));
    }

    #[test]
    fn integer_returns_promote_to_float() {
        let analyzer = analyze("fn ratio() -> float {\n    return 1;\n}\n");
        assert!(!analyzer.diagnostics.has_errors(), "{:?}", messages(&analyzer));
    }

    #[test]
    fn mismatched_return_literal_is_reported() {
        let analyzer = analyze("fn flag() -> bool {\n    return 1;\n}\n");
        let msgs = messages(&analyzer);
        assert!(analyzer.diagnostics.has_errors(), "expected an error");
        assert!(
            msgs.iter()
                .any(|m| m.contains("returns `bool`") && m.contains("`int`")),
            "unexpected diagnostics: {msgs:?}"
        );
    }

    #[test]
    fn a_variant_with_two_payload_fields_is_reported() {
        // The lowerer takes `fields.first()` and the payload struct has one slot per
        // variant, so the second field used to be dropped in silence.
        let analyzer = analyze("enum Pair {\n    One(int, int),\n}\n");
        let msgs = messages(&analyzer);
        assert!(analyzer.diagnostics.has_errors(), "expected an error");
        assert!(
            msgs.iter().any(|m| m.contains("payload fields")),
            "unexpected diagnostics: {msgs:?}"
        );
    }

    #[test]
    fn mismatched_return_from_call_is_reported() {
        let analyzer = analyze(
            "fn count() -> int {\n    return 1;\n}\n\nfn flag() -> bool {\n    return count();\n}\n",
        );
        let msgs = messages(&analyzer);
        assert!(
            msgs.iter()
                .any(|m| m.contains("function `flag` returns `bool`")),
            "unexpected diagnostics: {msgs:?}"
        );
    }

    #[test]
    fn value_returned_from_void_function_is_reported() {
        let analyzer = analyze("fn nothing() {\n    return 1;\n}\n");
        let msgs = messages(&analyzer);
        assert!(
            msgs.iter().any(|m| m.contains("has no return type")),
            "unexpected diagnostics: {msgs:?}"
        );
    }

    #[test]
    fn missing_return_value_is_reported() {
        let analyzer = analyze("fn needed() -> int {\n    return;\n}\n");
        let msgs = messages(&analyzer);
        assert!(
            msgs.iter().any(|m| m.contains("has no value")),
            "unexpected diagnostics: {msgs:?}"
        );
    }

    #[test]
    fn function_without_any_return_is_reported() {
        let analyzer = analyze("fn needed() -> int {\n    print(1);\n}\n");
        let msgs = messages(&analyzer);
        assert!(
            msgs.iter().any(|m| m.contains("no `return`")),
            "unexpected diagnostics: {msgs:?}"
        );
    }

    #[test]
    fn unknown_expression_types_are_not_guessed() {
        let analyzer = analyze("fn echo(x: int) -> int {\n    return x;\n}\n");
        assert!(
            !analyzer.diagnostics.has_errors(),
            "a known parameter type must satisfy the return type: {:?}",
            messages(&analyzer)
        );
    }

    #[test]
    fn correct_arguments_are_accepted() {
        let analyzer = analyze(
            "fn add(a: int, b: int) -> int {\n    return a + b;\n}\n\nfn main() {\n    print(add(1, 2));\n}\n",
        );
        assert!(!analyzer.diagnostics.has_errors(), "{:?}", messages(&analyzer));
    }

    #[test]
    fn wrong_arity_is_reported() {
        let analyzer = analyze(
            "fn add(a: int, b: int) -> int {\n    return a + b;\n}\n\nfn main() {\n    print(add(1));\n}\n",
        );
        let msgs = messages(&analyzer);
        assert!(
            msgs.iter()
                .any(|m| m.contains("takes 2 arguments, but 1 was given")),
            "unexpected diagnostics: {msgs:?}"
        );
    }

    #[test]
    fn wrong_argument_type_is_reported() {
        let analyzer = analyze(
            "fn takes_flag(flag: bool) {\n    print(flag);\n}\n\nfn main() {\n    takes_flag(1);\n}\n",
        );
        let msgs = messages(&analyzer);
        assert!(
            msgs.iter().any(|m| m.contains("argument 1 of `takes_flag` is `int`")),
            "unexpected diagnostics: {msgs:?}"
        );
    }

    #[test]
    fn integer_argument_promotes_to_float_parameter() {
        let analyzer = analyze(
            "fn scale(factor: float) -> float {\n    return factor;\n}\n\nfn main() {\n    print(scale(2));\n}\n",
        );
        assert!(!analyzer.diagnostics.has_errors(), "{:?}", messages(&analyzer));
    }

    #[test]
    fn return_type_error_points_at_the_return_value() {
        let analyzer = analyze("fn flag() -> bool {\n    return 1;\n}\n");
        let diagnostic = analyzer
            .diagnostics
            .iter()
            .find(|d| d.message.contains("return value is `int`"))
            .expect("expected a return type error");
        let span = diagnostic.span.expect("the diagnostic should carry a span");
        assert_eq!(
            (span.start.line, span.start.column),
            (2, 12),
            "the error should point at the returned expression, span was {span:?}"
        );
    }

    #[test]
    fn argument_type_error_points_at_the_argument() {
        let analyzer = analyze(
            "fn takes_flag(flag: bool) {\n    print(flag);\n}\n\nfn main() {\n    takes_flag(1);\n}\n",
        );
        let diagnostic = analyzer
            .diagnostics
            .iter()
            .find(|d| d.message.contains("argument 1 of `takes_flag`"))
            .expect("expected an argument type error");
        let span = diagnostic.span.expect("the diagnostic should carry a span");
        assert_eq!(
            (span.start.line, span.start.column),
            (6, 16),
            "the error should point at the argument, span was {span:?}"
        );
    }

    #[test]
    fn arity_error_points_at_the_call() {
        let analyzer = analyze(
            "fn add(a: int, b: int) -> int {\n    return a + b;\n}\n\nfn main() {\n    print(add(1));\n}\n",
        );
        let diagnostic = analyzer
            .diagnostics
            .iter()
            .find(|d| d.message.contains("takes 2 arguments"))
            .expect("expected an arity error");
        let span = diagnostic.span.expect("the diagnostic should carry a span");
        assert_eq!(
            (span.start.line, span.start.column),
            (6, 11),
            "the error should point at the call, span was {span:?}"
        );
    }

    #[test]
    fn struct_field_types_satisfy_return_types() {
        let analyzer = analyze(
            "struct Point {\n    x: int,\n    y: int,\n}\n\nfn get_x() -> int {\n    let p = Point { x: 1, y: 2 };\n    p.x\n}\n",
        );
        assert!(!analyzer.diagnostics.has_errors(), "{:?}", messages(&analyzer));
    }

    #[test]
    fn builtin_calls_are_declared_by_the_compiler() {
        let analyzer = analyze(
            "fn loud(text: String) {\n    __builtin_print(__builtin_strcat(text, \"!\"));\n}\n\nfn main() {\n    let n: int = __builtin_strlen(\"hi\");\n    print(n);\n}\n", 
        );
        assert!(
            !analyzer.diagnostics.has_errors(),
            "builtins must resolve without user declarations: {:?}",
            messages(&analyzer)
        );
    }

    #[test]
    fn generic_calls_are_accepted() {
        let analyzer = analyze(
            "fn id<T>(x: T) -> T {\n    x\n}\n\nfn main() {\n    print(id(1));\n    print(id(\"hi\"));\n}\n",
        );
        assert!(
            !analyzer.diagnostics.has_errors(),
            "generic calls must not be reported as type mismatches: {:?}",
            messages(&analyzer)
        );
    }

    #[test]
    fn unknown_argument_types_are_not_guessed() {
        let analyzer = analyze(
            "fn echo(value: bool) {\n    print(value);\n}\n\nfn main() {\n    echo(items[0]);\n}\n",
        );
        let msgs = messages(&analyzer);
        assert!(
            !msgs.iter().any(|m| m.contains("argument 1 of `echo`")),
            "an unknown argument type must not be reported as a mismatch: {msgs:?}"
        );
    }
}
