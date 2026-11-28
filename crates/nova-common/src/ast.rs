//! AST node definitions

use crate::span::Span;

/// Trait for all AST nodes
pub trait AstNode {
    fn span(&self) -> Span;
}

/// A complete program (compilation unit)
#[derive(Debug, Clone)]
pub struct Program {
    pub items: Vec<Item>,
    pub span: Span,
}

impl AstNode for Program {
    fn span(&self) -> Span {
        self.span
    }
}

/// Top-level item in a program
#[derive(Debug, Clone)]
pub enum Item {
    Function(Function),
    Struct(StructDef),
    Enum(EnumDef),
    Const(ConstDef),
    TypeAlias(TypeAlias),
    Use(UseDecl),
    Mod(ModuleDecl),
    Impl(ImplBlock),
    // There is no `Trait` variant. `trait` is not a keyword in `token.rs`, the
    // grammar has no production for it, and the parser never produces one — so a
    // variant here would be an AST node the compiler cannot construct, describing a
    // language feature that does not exist. See `docs/adr/0002-traits.md`.
}

impl AstNode for Item {
    fn span(&self) -> Span {
        match self {
            Item::Function(f) => f.span,
            Item::Struct(s) => s.span,
            Item::Enum(e) => e.span,
            Item::Const(c) => c.span,
            Item::TypeAlias(t) => t.span,
            Item::Use(u) => u.span,
            Item::Mod(m) => m.span,
            Item::Impl(i) => i.span,
        }
    }
}

/// Function definition
#[derive(Debug, Clone)]
pub struct Function {
    pub name: String,
    /// The module that declared this function, when it came from a `use`.
    ///
    /// `None` for the program being compiled. The loader sets it, because after merging there is
    /// nothing else to say where a function came from — and a call site needs that to resolve an
    /// unqualified name to the right module (ADR 0019). Spans cannot stand in: they carry line and
    /// column with no file, and 24 line:column positions are shared by two standard-library
    /// functions.
    pub module: Option<String>,
    pub generics: Vec<String>,
    pub params: Vec<Param>,
    pub return_type: Option<TypeExpr>,
    pub body: Option<Block>,
    pub is_pub: bool,
    pub span: Span,
}

impl AstNode for Function {
    fn span(&self) -> Span {
        self.span
    }
}

/// Function parameter
#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    pub typ: TypeExpr,
    pub span: Span,
}

impl AstNode for Param {
    fn span(&self) -> Span {
        self.span
    }
}

/// Block of statements
#[derive(Debug, Clone)]
pub struct Block {
    pub statements: Vec<Statement>,
    pub final_expr: Option<Box<Expr>>,
    pub span: Span,
}

impl AstNode for Block {
    fn span(&self) -> Span {
        self.span
    }
}

/// Statement in a block
#[derive(Debug, Clone)]
pub enum Statement {
    Let(LetStmt),
    Expr(Expr),
    Item(Item),
}

impl AstNode for Statement {
    fn span(&self) -> Span {
        match self {
            Statement::Let(l) => l.span,
            Statement::Expr(e) => e.span(),
            Statement::Item(i) => i.span(),
        }
    }
}

/// Let statement
#[derive(Debug, Clone)]
pub struct LetStmt {
    pub pattern: Pattern,
    pub typ: Option<TypeExpr>,
    pub init: Option<Expr>,
    pub is_mut: bool,
    pub span: Span,
}

impl AstNode for LetStmt {
    fn span(&self) -> Span {
        self.span
    }
}

/// Pattern for matching
#[derive(Debug, Clone)]
pub enum Pattern {
    Identifier(String),
    Tuple(Vec<Pattern>),
    Struct(String, Vec<(String, Pattern)>),
    EnumVariant(String, String, Option<Box<Pattern>>),
    /// A qualified path such as `LogLevel.DEBUG` or `Option::None`.
    Path(Vec<String>),
    Wildcard,
    Literal(Literal),
}

/// Type expression
#[derive(Debug, Clone)]
pub struct TypeExpr {
    pub name: String,
    pub generics: Vec<TypeExpr>,
    pub span: Span,
}

impl AstNode for TypeExpr {
    fn span(&self) -> Span {
        self.span
    }
}

/// Expression
#[derive(Debug, Clone)]
pub enum Expr {
    /// An expression together with the source span it was parsed from. The
    /// parser wraps every expression it returns from `parse_expr`; consumers
    /// either recurse into it or call [`Expr::unspanned`] when they need to
    /// match on the expression's shape.
    Spanned(Box<Expr>, Span),
    Literal(Literal),
    Identifier(String),
    Binary(Box<Expr>, BinOp, Box<Expr>),
    Unary(UnOp, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    Field(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Range(Box<Expr>, Box<Expr>),
    If(Box<Expr>, Block, Option<Block>),
    Match(Box<Expr>, Vec<MatchArm>),
    While(Box<Expr>, Block),
    For(Pattern, Box<Expr>, Block),
    Loop(Block),
    Block(Block),
    Return(Option<Box<Expr>>),
    Break,
    Continue,
    Assign(Box<Expr>, Box<Expr>),
    Cast(Box<Expr>, TypeExpr),
    Path(Vec<String>),
    /// `Name { field, other: value }` - a struct literal. `None` means the
    /// shorthand form, where the field value is the identifier of the same name.
    StructLiteral(String, Vec<(String, Option<Expr>)>),
    /// `(a, b)` - a tuple expression.
    Tuple(Vec<Expr>),
    /// `[a, b, c]` - an array literal.
    Array(Vec<Expr>),
    /// `|x, y: int| body` - a closure, with optional parameter types.
    Closure(Vec<(String, Option<TypeExpr>)>, Box<Expr>),
}

impl Expr {
    /// Strip every [`Expr::Spanned`] wrapper.
    pub fn unspanned(&self) -> &Expr {
        let mut expr = self;
        while let Expr::Spanned(inner, _) = expr {
            expr = inner;
        }
        expr
    }
}

impl AstNode for Expr {
    fn span(&self) -> Span {
        match self {
            Expr::Spanned(_, span) => *span,
            // Sub-expressions are not individually spanned yet; callers fall
            // back to the enclosing span when this is zero.
            _ => Span::zero(),
        }
    }
}

/// Match arm
#[derive(Debug, Clone)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub guard: Option<Expr>,
    pub body: Expr,
}

/// Literal value
#[derive(Debug, Clone)]
pub enum Literal {
    Integer(i64),
    Float(f64),
    String(String),
    Char(char),
    Bool(bool),
}

/// Binary operators
#[derive(Debug, Clone, Copy)]
pub enum BinOp {
    Add, Sub, Mul, Div, Rem,
    Eq, Ne, Lt, Gt, Le, Ge,
    And, Or,
    BitAnd, BitOr, BitXor, Shl, Shr,
}

/// Unary operators
#[derive(Debug, Clone, Copy)]
pub enum UnOp {
    Neg, Not, Deref, AddrOf,
}

/// Struct definition
#[derive(Debug, Clone)]
pub struct StructDef {
    pub name: String,
    pub generics: Vec<String>,
    pub fields: Vec<Field>,
    pub is_pub: bool,
    pub span: Span,
}

impl AstNode for StructDef {
    fn span(&self) -> Span {
        self.span
    }
}

/// Struct field
#[derive(Debug, Clone)]
pub struct Field {
    pub name: String,
    pub typ: TypeExpr,
    pub is_pub: bool,
    pub span: Span,
}

/// Enum definition
#[derive(Debug, Clone)]
pub struct EnumDef {
    pub name: String,
    pub generics: Vec<String>,
    pub variants: Vec<EnumVariant>,
    pub is_pub: bool,
    pub span: Span,
}

impl AstNode for EnumDef {
    fn span(&self) -> Span {
        self.span
    }
}

/// Enum variant
#[derive(Debug, Clone)]
pub struct EnumVariant {
    pub name: String,
    pub fields: Option<Vec<TypeExpr>>,
    pub span: Span,
}

/// Constant definition
#[derive(Debug, Clone)]
pub struct ConstDef {
    pub name: String,
    pub typ: Option<TypeExpr>,
    pub value: Expr,
    pub is_pub: bool,
    /// Parsed from `static NAME: T = value;` rather than `const`.
    pub is_static: bool,
    pub span: Span,
}

/// Type alias
#[derive(Debug, Clone)]
pub struct TypeAlias {
    pub name: String,
    pub generics: Vec<String>,
    pub typ: TypeExpr,
    pub is_pub: bool,
    pub span: Span,
}

/// Use declaration
#[derive(Debug, Clone)]
pub struct UseDecl {
    pub path: Vec<String>,
    pub alias: Option<String>,
    pub span: Span,
}

/// Module declaration
#[derive(Debug, Clone)]
pub struct ModuleDecl {
    pub name: String,
    pub is_pub: bool,
    pub span: Span,
}

/// Impl block
#[derive(Debug, Clone)]
pub struct ImplBlock {
    pub type_name: String,
    pub generics: Vec<String>,
    pub methods: Vec<Function>,
    pub span: Span,
}


/// Whether a closure parameter is used in a floating-point context in its own body.
///
/// `|x| x * 2.5` says something about `x`: the other operand is a `float`, and the language's rule
/// is that either operand being a float makes the expression one. So `x` is a `float`.
///
/// This exists in `nova-common` because **two passes need the same answer and a rule in one place
/// but not the other is how this construct came to have four different meanings** across the four
/// backends: sema types the closure, and the lowerer decides what C type to emit for the parameter.
/// One function, two callers.
///
/// The rule is deliberately narrow — a binary expression where this parameter is one side and a
/// float literal is the other — because a wider guess would be an inference pass, and a wrong one
/// produces a plausible number from the wrong type.
pub fn parameter_is_used_as_float(param: &str, body: &Expr) -> bool {
    fn is_float_literal(expr: &Expr) -> bool {
        match expr.unspanned() {
            Expr::Literal(Literal::Float(_)) => true,
            _ => false,
        }
    }

    fn is_param(expr: &Expr, param: &str) -> bool {
        matches!(expr.unspanned(), Expr::Identifier(name) if name == param)
    }

    fn walk(expr: &Expr, param: &str) -> bool {
        match expr.unspanned() {
            Expr::Binary(left, op, right) => {
                // A comparison yields a `bool`, so it says nothing about the operands' type.
                let arithmetic = matches!(
                    op,
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem
                );
                if arithmetic {
                    if (is_param(left, param) && is_float_literal(right))
                        || (is_param(right, param) && is_float_literal(left))
                    {
                        return true;
                    }
                }
                walk(left, param) || walk(right, param)
            }
            Expr::Unary(_, inner) => walk(inner, param),
            Expr::Call(callee, args) => {
                walk(callee, param) || args.iter().any(|arg| walk(arg, param))
            }
            Expr::Block(block) => block
                .statements
                .iter()
                .any(|statement| statement_mentions_float(statement, param))
                || block
                    .final_expr
                    .as_ref()
                    .is_some_and(|expr| walk(expr, param)),
            Expr::If(condition, then_block, else_block) => {
                walk(condition, param)
                    || then_block
                        .final_expr
                        .as_ref()
                        .is_some_and(|expr| walk(expr, param))
                    || else_block
                        .as_ref()
                        .and_then(|block| block.final_expr.as_ref())
                        .is_some_and(|expr| walk(expr, param))
            }
            _ => false,
        }
    }

    // `Statement` has three shapes: a `let`, an expression, and a nested item. A `return` is an
    // expression statement in this AST, so it is covered by the second.
    fn statement_mentions_float(statement: &Statement, param: &str) -> bool {
        match statement {
            Statement::Let(let_stmt) => let_stmt
                .init
                .as_ref()
                .is_some_and(|expr| walk(expr, param)),
            Statement::Expr(expr) => walk(expr, param),
            Statement::Item(_) => false,
        }
    }

    walk(body, param)
}
