//! Blood backend for the Nova compiler.
//!
//! Lowers SIR to Blood source — `anomalyco/blood`, MIT, v0.0.26 (2026-12-28).
//! Blood is pre-alpha: no backward compatibility before 1.0, and breaking changes
//! between patch releases. The version this file was written against is pinned by
//! archive SHA-256 in `.github/workflows/blood.yml`; a Blood release that changes
//! the syntax is a commit to this file, not a silent failure.
//!
//! The subset is what `validate` accepts and nothing else: `int`, `bool` and
//! `string` values, `print`, arithmetic, `if`, `while`, functions, recursion,
//! structs and tuples, `for` over a range, `match`, and `int` arrays as locals.
//! Everything else is refused by name.
//!
//! Three more Blood facts the later constructs rest on:
//!
//! - **An array is a `Vec<i64>`** with no literal form, so `[1, 2]` is a block
//!   expression that builds one; `array_push` / `array_len` lower to `.push()`
//!   and `.len().to_i64()`.
//! - **An index is a `u64`**, so a NOVA `int` index is written `.to_u64()`.
//! - **A top-level `let` is a `const`**, so a mutable global has no counterpart
//!   here and is refused.
//!
//! Two facts about Blood shape the emitter:
//!
//! - **Effects are checked at the call site.** `print` is
//!   `std.sys.Stdio.write_out`, which is `needs { std.sys.Stdio } fails { std.sys.IoError }`.
//!   A function that can reach `print` — directly or through a call — carries the
//!   same clauses, and a call to such a function is written with `?`. A function
//!   that cannot reach `print` carries neither, because a declared effect that is
//!   never used is a claim the program does not need to make.
//! - **An integer literal has no type of its own.** `let x = 0` is refused
//!   (`untyped_literal`), so every binding is emitted with the type its slot
//!   needs: `let x: i64 = 0`.

#![forbid(unsafe_code)]

use nova_common::sir::{
    reachable_functions, safe_identifier, SirBinOp, SirExpr, SirFunction, SirLiteral, SirProgram,
    SirStatement, SirUnOp,
};
use std::collections::{HashMap, HashSet};

/// The clauses a function that can reach `print` carries. Blood checks effects at
/// the call site, so a function calling one has to declare the same pair.
const EFFECTS: &str = " needs { std.sys.Stdio } fails { std.sys.IoError }";

/// The `print` helpers. `std.sys.Stdio.write_out` takes `[u8]`, so a string
/// goes through `std.bytes.of_str` and a number through `std.text.show`. NOVA's
/// `print` ends a line, so every helper writes the newline too — the C runtime
/// does that with `nova_print_newline()`, and the parity run is what noticed it
/// was missing.
/// `bool` goes through `show` because that is what the C reference prints:
/// `nova_print_bool` writes `true` / `false`, not `1` / `0`.
const PRELUDE: &str = r#"fn __nova_print_line(text: str) needs { std.sys.Stdio } fails { std.sys.IoError } {
    std.sys.Stdio.write_out(std.bytes.of_str(text))?
    std.sys.Stdio.write_out(std.bytes.of_str("\n"))?
}

fn __nova_print_str(text: str) needs { std.sys.Stdio } fails { std.sys.IoError } {
    __nova_print_line(text)?
}

fn __nova_print_int(value: i64) needs { std.sys.Stdio } fails { std.sys.IoError } {
    __nova_print_line(std.text.show(value))?
}

fn __nova_print_bool(value: bool) needs { std.sys.Stdio } fails { std.sys.IoError } {
    __nova_print_line(std.text.show(value))?
}

fn __nova_print_float(value: f64) needs { std.sys.Stdio } fails { std.sys.IoError } {
    __nova_print_line(__nova_g(value))?
}

// `printf("%g")`, which is what the C reference prints a float with. Blood's
// `std.text.show` for an f64 is the shortest text that reads back as the value
// (`100.0` prints as `100.0`, `1000000.0` as `1000000`), so it is not that.
// %g is six significant digits, scientific notation below 1e-4 and at 1e6 and
// above, trailing zeros stripped.
fn __nova_g_trim(text: str) -> str {
    let at: u64 = text.find("e") ?? text.len()
    let stop: u64 = at
    while stop > 0u64 && text[stop - 1u64..stop] == "0" {
        stop = stop - 1u64
    }
    if stop > 0u64 && text[stop - 1u64..stop] == "." {
        stop = stop - 1u64
    }
    let mantissa: str = text[0..stop]
    let exponent: str = text[at..text.len()]
    return "${mantissa}${exponent}"
}

fn __nova_g(value: f64) -> str {
    if value == 0.0 {
        return "0"
    }
    let magnitude: f64 = if value < 0.0 { -value } else { value }
    let exponent: i64 = 0
    let scaled: f64 = magnitude
    while scaled >= 10.0 {
        scaled = scaled / 10.0
        exponent = exponent + 1
    }
    while scaled < 1.0 {
        scaled = scaled * 10.0
        exponent = exponent - 1
    }
    if exponent < -4 || exponent >= 6 {
        return __nova_g_trim(std.text.fmt_f64_sci(value, 5))
    }
    let decimals: u64 = (5 - exponent).to_u64()
    let text: str = ""
    std.text.push_f64_trimmed(mut text, value, decimals.to_u8())
    return text
}
"#;

/// Does the program stay inside the subset this backend can express?
///
/// The rule every backend here follows: reject what you cannot express, never
/// emit a placeholder that compiles and misbehaves. The CLI calls this before
/// `generate`, so a refusal is a message naming the construct.
pub fn validate(program: &SirProgram) -> Result<(), &'static str> {
    // Only what is reachable from the entry point matters: a `use core;` program
    // imports the whole module, including helpers this backend cannot compile,
    // and must still run when none of them are called.
    let Some(reachable) = reachable_functions(program) else {
        return Ok(());
    };
    // Blood has no mutable top-level value: a top-level `let` is a `const`. Only
    // a global a reachable function actually touches is a refusal — a `use core;`
    // program pulls in the whole module, globals included, and none of them may
    // be used.
    if !program.globals.is_empty() && references_global(program, &reachable) {
        // A global is a stateful service whose state is one `i64` per global, so
        // a global of any other type has no representation here.
        if program.globals.iter().any(|g| !is_int(&g.typ)) {
            return Err("a global variable");
        }
    }
    let known: HashSet<&str> = program.functions.iter().map(|f| f.name.as_str()).collect();
    let structs: HashSet<&str> = program.structs.iter().map(|s| s.name.as_str()).collect();
    // Callee -> its parameter types, so an array argument can be recognised by
    // the slot it is passed to.
    let signatures: HashMap<&str, Vec<&str>> = program
        .functions
        .iter()
        .map(|f| {
            (
                f.name.as_str(),
                f.params.iter().map(|p| p.typ.as_str()).collect::<Vec<_>>(),
            )
        })
        .collect();
    for function in &program.functions {
        if !reachable.contains(&function.name) {
            continue;
        }
        // An environment constructor builds a C heap `void*` through
        // `nova_env_new`; the emitter writes the struct directly instead, so its
        // body is not looked at.
        if function.name.starts_with("__env_") {
            continue;
        }
        if let Some(ret) = function.return_type.as_deref() {
            if !is_supported_type(ret, &structs) {
                return Err("a return type outside int, bool, string, void and a struct");
            }
            if is_entry(&function.name) && !is_void(ret) && !is_int(ret) {
                return Err("a main that returns something other than int");
            }
        }
        for param in &function.params {
            // An array parameter is supported: it is a `Vec<i64>`, and Blood's
            // borrow convention (`mut v: Vec<i64>` when the function writes
            // through it) is emitted from `mutated_params`.
            if !is_supported_type(&param.typ, &structs) && !is_array_type(&param.typ) {
                return Err("a parameter of this type");
            }
        }
        validate_statements(&function.body, &known, &structs, &signatures)?;
    }
    Ok(())
}

fn validate_statements(
    stmts: &[SirStatement],
    known: &HashSet<&str>,
    structs: &HashSet<&str>,
    signatures: &HashMap<&str, Vec<&str>>,
) -> Result<(), &'static str> {
    for stmt in stmts {
        match stmt.peel() {
            SirStatement::Let { value, .. } => validate_expr(value, known, structs, signatures)?,
            SirStatement::Expr(expr) => validate_expr(expr, known, structs, signatures)?,
            SirStatement::Return(Some(expr)) => validate_expr(expr, known, structs, signatures)?,
            SirStatement::Return(None) => {}
            SirStatement::If {
                condition,
                then_block,
                else_block,
            } => {
                validate_expr(condition, known, structs, signatures)?;
                validate_statements(then_block, known, structs, signatures)?;
                if let Some(else_block) = else_block {
                    validate_statements(else_block, known, structs, signatures)?;
                }
            }
            SirStatement::While { condition, body } => {
                validate_expr(condition, known, structs, signatures)?;
                validate_statements(body, known, structs, signatures)?;
            }
            SirStatement::Block(body) => validate_statements(body, known, structs, signatures)?,
            SirStatement::For { iterable, body, .. } => {
                // A `for` over a range is `for i in a..b`; anything else has no
                // counterpart here.
                let SirExpr::BinOp {
                    left,
                    op: SirBinOp::Range,
                    right,
                } = iterable
                else {
                    return Err("a for loop over something that is not a range");
                };
                validate_expr(left, known, structs, signatures)?;
                validate_expr(right, known, structs, signatures)?;
                validate_statements(body, known, structs, signatures)?;
            }
            SirStatement::Switch {
                scrutinee,
                cases,
                default,
            } => {
                validate_expr(scrutinee, known, structs, signatures)?;
                for (constant, body) in cases {
                    validate_expr(constant, known, structs, signatures)?;
                    validate_statements(body, known, structs, signatures)?;
                }
                if let Some(default) = default {
                    validate_statements(default, known, structs, signatures)?;
                }
            }
            SirStatement::Break => return Err("break"),
            SirStatement::Continue => return Err("continue"),
            SirStatement::Spanned(inner, _) => {
                validate_statements(std::slice::from_ref(inner.as_ref()), known, structs, signatures)?
            }
        }
    }
    Ok(())
}

fn validate_expr(
    expr: &SirExpr,
    known: &HashSet<&str>,
    structs: &HashSet<&str>,
    signatures: &HashMap<&str, Vec<&str>>,
) -> Result<(), &'static str> {
    match expr {
        SirExpr::Literal(lit) => match lit {
            SirLiteral::Int(_) | SirLiteral::Bool(_) | SirLiteral::String(_) => Ok(()),
            SirLiteral::Float(_) => Ok(()),
            SirLiteral::Char(_) => Err("a char literal"),
            SirLiteral::Unit => Err("a unit literal"),
        },
        SirExpr::Var(_) => Ok(()),
        SirExpr::BinOp { left, op, right } => {
            if matches!(op, SirBinOp::Range) {
                return Err("a range");
            }
            validate_expr(left, known, structs, signatures)?;
            validate_expr(right, known, structs, signatures)
        }
        SirExpr::UnaryOp { operand, .. } => validate_expr(operand, known, structs, signatures),
        SirExpr::Call { callee, args } => {
            if callee == "print" || callee == "println" {
                if args.len() != 1 {
                    return Err("a multi-argument print");
                }
                validate_expr(&args[0], known, structs, signatures)?;
                return Ok(());
            }
            let builtin = is_supported_builtin(callee);
            if !builtin && !known.contains(callee.as_str()) {
                return Err("a builtin call");
            }
            let param_types = signatures.get(callee.as_str()).cloned().unwrap_or_default();
            for (index, arg) in args.iter().enumerate() {
                // `&x` / `*x` around an array argument is the lowerer's borrow
                // marker for a by-reference parameter. It is transparent here: a
                // Blood `Vec` is a handle and its borrow is written `mut`.
                let borrowed = match arg {
                    SirExpr::AddressOf(inner) | SirExpr::Deref(inner) => Some(inner.as_ref()),
                    _ => None,
                };
                let array_slot = (builtin && index == 0)
                    || param_types.get(index).is_some_and(|typ| is_array_type(typ));
                match borrowed {
                    Some(inner) if array_slot => {
                        validate_expr(inner, known, structs, signatures)?
                    }
                    Some(_) => return Err("a reference"),
                    None => validate_expr(arg, known, structs, signatures)?,
                }
            }
            Ok(())
        }
        SirExpr::Assign { value, .. } => validate_expr(value, known, structs, signatures),
        SirExpr::Typed { expr, .. } => validate_expr(expr, known, structs, signatures),
        SirExpr::If {
            condition,
            then_expr,
            else_expr,
        } => {
            validate_expr(condition, known, structs, signatures)?;
            validate_expr(then_expr, known, structs, signatures)?;
            match else_expr {
                Some(else_expr) => validate_expr(else_expr, known, structs, signatures),
                None => Ok(()),
            }
        }
        SirExpr::Block(stmts, tail) => {
            // A block of `let`s and expressions is a Blood block expression on one
            // line. Anything with control flow inside is not: that would need the
            // multi-line emitter, and it is refused rather than half-emitted.
            for stmt in stmts {
                match stmt.peel() {
                    SirStatement::Let { value, .. } => {
                        validate_expr(value, known, structs, signatures)?
                    }
                    SirStatement::Expr(expr) => {
                        validate_expr(expr, known, structs, signatures)?
                    }
                    _ => return Err("a block expression"),
                }
            }
            match tail {
                Some(tail) => validate_expr(tail, known, structs, signatures),
                None => Ok(()),
            }
        }
        SirExpr::Array(items) => {
            // An array is a `Vec<i64>` here, so an element that is visibly not an
            // `int` is refused rather than emitted into a vector of the wrong type.
            for item in items {
                let literal = match item {
                    SirExpr::Typed { expr, .. } => expr.as_ref(),
                    other => other,
                };
                if matches!(
                    literal,
                    SirExpr::Literal(SirLiteral::Float(_))
                        | SirExpr::Literal(SirLiteral::String(_))
                        | SirExpr::Literal(SirLiteral::Bool(_))
                ) {
                    return Err("an array whose elements are not int");
                }
                validate_expr(item, known, structs, signatures)?;
            }
            Ok(())
        }
        SirExpr::Index { array, index } => {
            validate_expr(array, known, structs, signatures)?;
            validate_expr(index, known, structs, signatures)
        }
        SirExpr::IndexAssign {
            array,
            index,
            value,
        } => {
            validate_expr(array, known, structs, signatures)?;
            validate_expr(index, known, structs, signatures)?;
            validate_expr(value, known, structs, signatures)
        }
        SirExpr::StringSlice { .. } => Err("a string slice"),
        SirExpr::Tuple { name, items } => {
            if !structs.contains(name.as_str()) {
                return Err("a tuple");
            }
            for item in items {
                validate_expr(item, known, structs, signatures)?;
            }
            Ok(())
        }
        SirExpr::Closure { env, .. } => match env {
            Some(env) => validate_expr(env, known, structs, signatures),
            None => Ok(()),
        },
        SirExpr::EnvAccess { .. } => Ok(()),
        SirExpr::CallValue { callee, args, .. } => {
            validate_expr(callee, known, structs, signatures)?;
            for arg in args {
                validate_expr(arg, known, structs, signatures)?;
            }
            Ok(())
        }
        SirExpr::SizeOf(_) => Err("sizeof"),
        SirExpr::Cast { .. } => Err("a cast"),
        SirExpr::AddressOf(_) | SirExpr::Deref(_) => Err("a reference"),
        SirExpr::StructLiteral { name, fields } => {
            if !structs.contains(name.as_str()) {
                return Err("a struct");
            }
            for (_, value) in fields {
                validate_expr(value, known, structs, signatures)?;
            }
            Ok(())
        }
        SirExpr::FieldAccess { object, .. } => validate_expr(object, known, structs, signatures),
        SirExpr::FieldAssign { object, value, .. } => {
            validate_expr(object, known, structs, signatures)?;
            validate_expr(value, known, structs, signatures)
        }
    }
}

/// Emits one Blood source file from SIR.
pub struct BloodBackend {
    output: String,
    indent_level: usize,
    /// Declared return type of every function, so a call's value has a type.
    return_types: HashMap<String, String>,
    /// Type of each binding in the function being written. Blood needs the type
    /// on the binding, and SIR carries it only sometimes.
    local_types: HashMap<String, String>,
    /// Functions that can reach `print`, directly or through a call.
    printing: HashSet<String>,
    /// Struct names the program declares, so a type name maps to itself.
    structs: HashSet<String>,
    /// Per function, the parameters an array is mutated through.
    mut_params: HashMap<String, HashSet<usize>>,
    /// Global names, and the functions that touch one (directly or by calling one).
    globals: HashSet<String>,
    uses_globals: HashSet<String>,
    /// Closure signature -> (lifted function, has an environment), in the order
    /// their enum variants are numbered. A closure that captures nothing has no
    /// environment struct, though its lifted function still names one.
    closure_enums: HashMap<String, Vec<(String, bool)>>,
    /// Struct name -> its fields, for the `__env_N` constructors.
    struct_fields: HashMap<String, Vec<String>>,
    /// Function name -> its parameter types, for a closure literal wrapper.
    fn_params: HashMap<String, Vec<String>>,
    /// Return type of the function being written.
    current_return: String,
}

impl BloodBackend {
    pub fn new() -> Self {
        Self {
            output: String::new(),
            indent_level: 0,
            return_types: HashMap::new(),
            local_types: HashMap::new(),
            printing: HashSet::new(),
            structs: HashSet::new(),
            mut_params: HashMap::new(),
            globals: HashSet::new(),
            uses_globals: HashSet::new(),
            closure_enums: HashMap::new(),
            struct_fields: HashMap::new(),
            fn_params: HashMap::new(),
            current_return: String::new(),
        }
    }

    pub fn generate(&mut self, program: &SirProgram) -> String {
        self.output.clear();
        self.return_types = program
            .functions
            .iter()
            .map(|f| {
                (
                    f.name.clone(),
                    f.return_type.clone().unwrap_or_else(|| "void".to_string()),
                )
            })
            .collect();
        self.printing = printing_functions(program);
        self.structs = program.structs.iter().map(|s| s.name.clone()).collect();
        self.mut_params = mutated_params(program);
        self.globals = program.globals.iter().map(|g| g.name.clone()).collect();
        self.uses_globals = global_functions(program);
        self.fn_params = program
            .functions
            .iter()
            .map(|f| {
                (
                    f.name.clone(),
                    f.params.iter().map(|p| p.typ.clone()).collect(),
                )
            })
            .collect();
        self.closure_enums = collect_closures(program)
            .into_iter()
            .map(|(signature, names)| {
                let variants = names
                    .into_iter()
                    .map(|name| {
                        let has_env = program
                            .functions
                            .iter()
                            .find(|f| f.name == name)
                            .and_then(|f| f.env_type.clone())
                            .is_some_and(|env| self.structs.contains(&env));
                        (name, has_env)
                    })
                    .collect();
                (signature, variants)
            })
            .collect();
        self.struct_fields = program
            .structs
            .iter()
            .map(|s| (s.name.clone(), s.fields.iter().map(|f| f.name.clone()).collect()))
            .collect();

        self.output.push_str("namespace nova\n\n");
        self.output.push_str(PRELUDE);
        self.output.push('\n');

        // A global is a stateful service: Blood has no mutable top-level value,
        // and a `const` cannot hold interior mutability. The layer keeps one
        // mutex-guarded `i64` per global; `main` provides it.
        if !self.globals.is_empty() {
            self.output.push_str(&self.global_service(program));
            self.output.push('\n');
        }

        // One enum per closure signature: the environment and the code pointer.
        for (signature, names) in &self.closure_enums {
            let mut variants: Vec<String> = Vec::new();
            for (index, (name, has_env)) in names.iter().enumerate() {
                let Some(lifted) = program.functions.iter().find(|f| &f.name == name) else {
                    continue;
                };
                let mut pointer: Vec<String> = Vec::new();
                if *has_env {
                    let env = lifted
                        .env_type
                        .clone()
                        .unwrap_or_else(|| "()".to_string());
                    pointer.push(self.blood_type(&env));
                }
                for param in &lifted.params {
                    pointer.push(self.blood_type(&param.typ));
                }
                let ret = lifted
                    .return_type
                    .clone()
                    .unwrap_or_else(|| "void".to_string());
                let arrow = if is_void(&ret) {
                    String::new()
                } else {
                    format!(" -> {}", self.blood_type(&ret))
                };
                let env_field = if *has_env {
                    let env = lifted.env_type.clone().unwrap_or_default();
                    format!("env: {}, ", self.blood_type(&env))
                } else {
                    String::new()
                };
                variants.push(format!(
                    "    V{} {{ {}code: fn({}){} }},",
                    index,
                    env_field,
                    pointer.join(", "),
                    arrow
                ));
            }
            self.output.push_str(&format!(
                "enum {} {{\n{}\n}}\n\n",
                closure_enum_name(signature),
                variants.join("\n")
            ));
        }

        // User structs and the generated tuple structs (`NovaTuple_int_int`).
        for structure in &program.structs {
            let fields: Vec<String> = structure
                .fields
                .iter()
                .map(|field| format!("    {}: {}", field.name, self.blood_type(&field.typ)))
                .collect();
            self.output.push_str(&format!(
                "struct {} {{\n{}\n}}\n\n",
                structure.name,
                fields.join("\n")
            ));
        }

        let reachable = reachable_functions(program);
        for function in &program.functions {
            if reachable
                .as_ref()
                .is_some_and(|names| !names.contains(&function.name))
            {
                continue;
            }
            // The entry point is emitted by `generate_entry`, under the name the
            // wrapper calls and with the return type Blood's `main` allows.
            if is_entry(&function.name) {
                continue;
            }
            let name = safe_identifier(&function.name);
            self.generate_function(function, &name);
            self.output.push('\n');
        }

        self.generate_entry(program);
        self.output.clone()
    }

    fn generate_function(&mut self, func: &SirFunction, emitted: &str) {
        // An environment constructor returns the struct itself: the C body builds a
        // heap `void*` through `nova_env_new`, which has no counterpart here.
        if let Some(id) = func.name.strip_prefix("__env_") {
            let struct_name = format!("__Env_{id}");
            if let Some(fields) = self.struct_fields.get(&struct_name).cloned() {
                let params: Vec<String> = func
                    .params
                    .iter()
                    .map(|p| format!("{}: {}", p.name, self.blood_type(&p.typ)))
                    .collect();
                // A parameter is a read borrow: returning the struct moves out of
                // it (`moved_read_param`), so every field is cloned.
                let values: Vec<String> = fields
                    .iter()
                    .map(|field| format!("{}: {}.clone()", field, field))
                    .collect();
                self.writeln(&format!(
                    "fn {}({}) -> {} {{",
                    emitted,
                    params.join(", "),
                    struct_name
                ));
                self.writeln(&format!(
                    "    return {} {{ {} }}",
                    struct_name,
                    values.join(", ")
                ));
                self.writeln("}");
                return;
            }
        }

        self.local_types.clear();
        for param in &func.params {
            self.local_types.insert(param.name.clone(), param.typ.clone());
        }

        let mut params: Vec<String> = Vec::new();
        if let Some(env_type) = &func.env_type {
            if self.structs.contains(env_type) {
                params.push(format!("__env: {}", self.blood_type(env_type)));
            }
        }
        let declared: Vec<String> = func
            .params
            .iter()
            .enumerate()
            .map(|(index, param)| {
                let writes = is_array_type(&param.typ)
                    && self
                        .mut_params
                        .get(&func.name)
                        .is_some_and(|set| set.contains(&index));
                format!(
                    "{}{}: {}",
                    if writes { "mut " } else { "" },
                    param.name,
                    self.blood_type(&param.typ)
                )
            })
            .collect();
        params.extend(declared);
        let ret = func
            .return_type
            .clone()
            .unwrap_or_else(|| "void".to_string());
        self.current_return = ret.clone();
        let signature_return = if is_void(&ret) {
            String::new()
        } else {
            format!(" -> {}", self.blood_type(&ret))
        };
        let effects = self.effects_for(&func.name);

        self.writeln(&format!(
            "fn {}({}){}{} {{",
            emitted,
            params.join(", "),
            signature_return,
            effects
        ));
        self.indent_level += 1;
        for stmt in &func.body {
            self.generate_statement(stmt);
        }
        self.indent_level -= 1;
        self.writeln("}");
    }

    /// NOVA's `main` becomes `__nova_main`, and a generated `main` calls it.
    ///
    /// Blood's `main` returns `()` or a `u8` exit status, so a NOVA `main`
    /// returning `int` cannot be emitted as Blood's `main` directly. The wrapper
    /// is the same shape as `blood new`'s own template.
    fn generate_entry(&mut self, program: &SirProgram) {
        let Some(entry) = program
            .functions
            .iter()
            .find(|f| is_entry(&f.name))
        else {
            return;
        };

        self.generate_function(entry, "__nova_main");
        self.output.push('\n');

        let ret = entry
            .return_type
            .clone()
            .unwrap_or_else(|| "void".to_string());
        // `main` provides the globals layer itself, so it leaves that service out
        // of its own `needs` row.
        let effects = self.effects_for_entry(&entry.name);
        let call = if self.printing.contains(&entry.name) {
            "__nova_main()?"
        } else {
            "__nova_main()"
        };
        let value = if is_void(&ret) {
            call.to_string()
        } else {
            format!("{}.to_u8()", call)
        };
        let signature = if is_void(&ret) {
            format!("pub fn main(){} {{", effects)
        } else {
            format!("pub fn main() -> u8{} {{", effects)
        };
        self.writeln(&signature);
        if self.uses_globals.contains(&entry.name) {
            self.writeln("    provide { __NovaGlobals.Live } {");
            self.writeln(&format!("        {}", value));
            self.writeln("    }");
        } else {
            self.writeln(&format!("    {}", value));
        }
        self.writeln("}");
    }

    /// The effect clauses a function carries: `print` needs `std.sys.Stdio` and
    /// can fail with `IoError`; a global needs the `__NovaGlobals` service.
    fn effects_for(&self, name: &str) -> String {
        let prints = self.printing.contains(name);
        let globals = self.uses_globals.contains(name);
        if !prints && !globals {
            return String::new();
        }
        let mut needs: Vec<&str> = Vec::new();
        if prints {
            needs.push("std.sys.Stdio");
        }
        if globals {
            needs.push("__NovaGlobals");
        }
        let fails = if prints { " fails { std.sys.IoError }" } else { "" };
        format!(" needs {{ {} }}{}", needs.join(", "), fails)
    }

    /// The same, for `main`, which provides the globals layer itself.
    fn effects_for_entry(&self, name: &str) -> String {
        let prints = self.printing.contains(name);
        if !prints {
            return String::new();
        }
        " needs { std.sys.Stdio } fails { std.sys.IoError }".to_string()
    }

    /// The service and the layer behind NOVA's globals.
    fn global_service(&self, program: &SirProgram) -> String {
        let mut service = String::from("service __NovaGlobals {\n");
        for global in &program.globals {
            service.push_str(&format!("    fn get_{name}() -> i64;\n", name = global.name));
            service.push_str(&format!(
                "    fn set_{name}(v: i64);\n",
                name = global.name
            ));
        }
        service.push_str("}\n\n");

        let mut layer = String::from("layer __NovaGlobals.Live: __NovaGlobals {\n");
        for global in &program.globals {
            let start = match &global.init_value {
                Some(SirExpr::Literal(SirLiteral::Int(n))) => n.to_string(),
                _ => "0".to_string(),
            };
            layer.push_str(&format!(
                "    let state_{name}: std.sync.Shared<std.sync.Mutex<i64>> = std.sync.Shared.new_mutex<i64>({start})\n",
                name = global.name,
                start = start
            ));
        }
        for global in &program.globals {
            layer.push_str(&format!(
                "    fn get_{name}() -> i64 {{\n        return std.sync.Shared.with_mutex<i64, i64>(state_{name}, |mut st: i64| -> i64 {{ st }})\n    }}\n",
                name = global.name
            ));
            layer.push_str(&format!(
                "    fn set_{name}(v: i64) {{\n        std.sync.Shared.with_mutex<i64, ()>(state_{name}, |mut st: i64| {{ st = v }})\n    }}\n",
                name = global.name
            ));
        }
        layer.push_str("}\n");
        service.push_str(&layer);
        service
    }

    fn generate_statement(&mut self, stmt: &SirStatement) {
        match stmt.peel() {
            SirStatement::Let { name, typ, value } => {
                // A tuple literal carries its generated struct name even when the
                // binding's recorded type says `int` — the same thing the Rust
                // backend had to read out of the SIR.
                let peeled = match value {
                    SirExpr::Typed { expr, .. } => expr.as_ref(),
                    other => other,
                };
                let declared = match peeled {
                    SirExpr::Tuple { name, .. } => name.clone(),
                    _ => typ.clone().unwrap_or_else(|| self.infer_type(value)),
                };
                let value_str = self.expr(value);
                self.local_types.insert(name.clone(), declared.clone());
                self.writeln(&format!(
                    "let {}: {} = {}",
                    name,
                    self.blood_type(&declared),
                    value_str
                ));
            }
            SirStatement::Expr(expr) => {
                let line = self.expr(expr);
                self.writeln(&line);
            }
            SirStatement::Return(Some(expr)) => {
                // `print` is unit-valued, but a closure whose body is a `print` is
                // inferred as returning `int` — the Rust backend special-cases the
                // same shape, and the lifted closure returned `()` without it.
                let peeled = match expr {
                    SirExpr::Typed { expr, .. } => expr.as_ref(),
                    other => other,
                };
                if let SirExpr::Call { callee, .. } = peeled {
                    if callee == "print" || callee == "println" {
                        let line = self.expr(expr);
                        self.writeln(&line);
                        let default = self.default_for(&self.current_return.clone());
                        self.writeln(&format!("return {}", default));
                        return;
                    }
                }
                let value = self.returned(expr);
                self.writeln(&format!("return {}", value));
            }
            SirStatement::Return(None) => self.writeln("return"),
            SirStatement::If {
                condition,
                then_block,
                else_block,
            } => {
                let cond = self.expr(condition);
                self.writeln(&format!("if {} {{", cond));
                self.indent_level += 1;
                for stmt in then_block {
                    self.generate_statement(stmt);
                }
                self.indent_level -= 1;
                if let Some(else_block) = else_block {
                    self.writeln("} else {");
                    self.indent_level += 1;
                    for stmt in else_block {
                        self.generate_statement(stmt);
                    }
                    self.indent_level -= 1;
                }
                self.writeln("}");
            }
            SirStatement::While { condition, body } => {
                let cond = self.expr(condition);
                self.writeln(&format!("while {} {{", cond));
                self.indent_level += 1;
                for stmt in body {
                    self.generate_statement(stmt);
                }
                self.indent_level -= 1;
                self.writeln("}");
            }
            SirStatement::For {
                pattern,
                iterable,
                body,
            } => {
                // `validate` accepts only a range, so this is the only shape.
                if let SirExpr::BinOp {
                    left,
                    op: SirBinOp::Range,
                    right,
                } = iterable
                {
                    let start = self.expr(left);
                    let end = self.expr(right);
                    self.writeln(&format!("for {} in {}..{} {{", pattern, start, end));
                    self.indent_level += 1;
                    for stmt in body {
                        self.generate_statement(stmt);
                    }
                    self.indent_level -= 1;
                    self.writeln("}");
                }
            }
            SirStatement::Switch {
                scrutinee,
                cases,
                default,
            } => {
                // Blood has no C-style fallthrough; an if/else chain says the same.
                let mut fallback: Vec<SirStatement> = default.clone().unwrap_or_default();
                for (constant, body) in cases.iter().rev() {
                    fallback = vec![SirStatement::If {
                        condition: SirExpr::BinOp {
                            left: Box::new(scrutinee.clone()),
                            op: SirBinOp::Eq,
                            right: Box::new(constant.clone()),
                        },
                        then_block: body.clone(),
                        else_block: Some(fallback),
                    }];
                }
                for stmt in &fallback {
                    self.generate_statement(stmt);
                }
            }
            SirStatement::Block(body) => {
                self.writeln("{");
                self.indent_level += 1;
                for stmt in body {
                    self.generate_statement(stmt);
                }
                self.indent_level -= 1;
                self.writeln("}");
            }
            // `validate` refuses the rest before this runs.
            _ => {}
        }
    }

    fn expr(&self, expr: &SirExpr) -> String {
        match expr {
            SirExpr::Literal(lit) => match lit {
                SirLiteral::Int(n) => n.to_string(),
                SirLiteral::Float(f) => float_literal(*f),
                SirLiteral::Bool(b) => b.to_string(),
                SirLiteral::String(s) => {
                    format!("\"{}\"", nova_common::escape_string_literal(s))
                }
                _ => "()".to_string(),
            },
            SirExpr::Var(name) => {
                if self.globals.contains(name) {
                    format!("__NovaGlobals.get_{}()", name)
                } else {
                    name.clone()
                }
            }
            // The lowerer's borrow markers around an array argument: a `Vec` is a
            // handle, so the value is the same expression.
            SirExpr::AddressOf(inner) | SirExpr::Deref(inner) => self.expr(inner),
            SirExpr::BinOp { left, op, right } => format!(
                "({} {} {})",
                self.expr(left),
                binary_op(op),
                self.expr(right)
            ),
            SirExpr::UnaryOp { op, operand } => match op {
                SirUnOp::Neg => format!("(-{})", self.expr(operand)),
                SirUnOp::Not => format!("(!{})", self.expr(operand)),
            },
            SirExpr::Call { callee, args } => self.call(callee, args),
            SirExpr::Assign { target, value } => {
                if self.globals.contains(target) {
                    format!("__NovaGlobals.set_{}({})", target, self.expr(value))
                } else {
                    format!("{} = {}", target, self.expr(value))
                }
            }
            SirExpr::Typed { expr, typ } => {
                if let SirExpr::Closure { name, env } = expr.as_ref() {
                    self.closure_value(name, env.as_deref(), typ)
                } else {
                    self.expr(expr)
                }
            }
            SirExpr::Closure { name, env } => self.closure_value(name, env.as_deref(), ""),
            SirExpr::EnvAccess { field, .. } => format!("__env.{}", field),
            SirExpr::CallValue {
                callee,
                args,
                return_type,
                params,
            } => {
                let signature = format!("fn({}) -> {}", params.join(", "), return_type);
                let values: Vec<String> = args.iter().map(|arg| self.expr(arg)).collect();
                let call_args = if values.is_empty() {
                    "env".to_string()
                } else {
                    format!("env, {}", values.join(", "))
                };
                let arms: Vec<String> = self
                    .closure_enums
                    .get(&signature)
                    .map(|variants| {
                        variants
                            .iter()
                            .enumerate()
                            .map(|(index, (_, has_env))| {
                                if *has_env {
                                    format!(".V{} {{ env, code }} => code({})", index, call_args)
                                } else {
                                    format!(
                                        ".V{} {{ code }} => code({})",
                                        index,
                                        values.join(", ")
                                    )
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                format!("match {} {{ {} }}", self.expr(callee), arms.join(", "))
            }
            SirExpr::If {
                condition,
                then_expr,
                else_expr,
            } => {
                let cond = self.expr(condition);
                let then = self.expr(then_expr);
                match else_expr {
                    Some(else_expr) => format!(
                        "if {} {{ {} }} else {{ {} }}",
                        cond,
                        then,
                        self.expr(else_expr)
                    ),
                    None => format!("if {} {{ {} }}", cond, then),
                }
            }
            SirExpr::Block(stmts, tail) => self.block_expr(stmts, tail.as_deref()),
            SirExpr::Array(items) => {
                // A one-line block expression: `Vec` has no literal form.
                let mut parts: Vec<String> =
                    vec!["let __nova_array = Vec.new<i64>()".to_string()];
                for item in items {
                    parts.push(format!("__nova_array.push({})", self.expr(item)));
                }
                parts.push("__nova_array".to_string());
                format!("{{ {} }}", parts.join("; "))
            }
            SirExpr::Index { array, index } => {
                format!("{}[{}]", self.expr(array), self.index_expr(index))
            }
            SirExpr::IndexAssign {
                array,
                index,
                value,
            } => format!(
                "{}[{}] = {}",
                self.expr(array),
                self.index_expr(index),
                self.expr(value)
            ),
            SirExpr::Tuple { name, items } => {
                let fields: Vec<String> = items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| format!("_{}: {}", index, self.expr(item)))
                    .collect();
                format!("{} {{ {} }}", name, fields.join(", "))
            }
            SirExpr::StructLiteral { name, fields } => {
                let fields: Vec<String> = fields
                    .iter()
                    .map(|(field, value)| format!("{}: {}", field, self.expr(value)))
                    .collect();
                format!("{} {{ {} }}", name, fields.join(", "))
            }
            SirExpr::FieldAccess { object, field, .. } => {
                format!("({}).{}", self.expr(object), field)
            }
            SirExpr::FieldAssign {
                object,
                field,
                value,
                ..
            } => format!(
                "({}).{} = {}",
                self.expr(object),
                field,
                self.expr(value)
            ),
            _ => "()".to_string(),
        }
    }

    /// A returned value, with `.clone()` on a `str` that borrows.
    ///
    /// A Blood parameter is a read borrow, and a local bound from one keeps that
    /// borrow. Returning it moves out of the borrow, which Blood refuses
    /// (`moved_read_param`) — `examples/web/app.nova` is the case that found this.
    /// `.clone()` is the fix Blood's own message names.
    /// The value a `return` of a unit expression gives back in a typed slot.
    fn default_for(&self, typ: &str) -> String {
        match typ {
            "bool" => "false".to_string(),
            "string" | "String" | "str" => "\"\"".to_string(),
            "float" | "f32" | "f64" => "0.0".to_string(),
            "void" | "()" | "" => "()".to_string(),
            _ => "0".to_string(),
        }
    }

    fn returned(&self, expr: &SirExpr) -> String {
        let value = self.expr(expr);
        if self.borrows_string(expr) {
            format!("{}.clone()", value)
        } else {
            value
        }
    }

    fn borrows_string(&self, expr: &SirExpr) -> bool {
        match expr {
            SirExpr::Typed { expr, typ } => {
                typ == "string" || self.borrows_string(expr)
            }
            SirExpr::Var(_) | SirExpr::EnvAccess { .. } => self.infer_type(expr) == "string",
            _ => false,
        }
    }

    fn call(&self, callee: &str, args: &[SirExpr]) -> String {
        if callee == "print" || callee == "println" {
            let Some(arg) = args.first() else {
                return "()".to_string();
            };
            let helper = match self.print_kind(arg) {
                "string" => "__nova_print_str",
                "bool" => "__nova_print_bool",
                "float" => "__nova_print_float",
                _ => "__nova_print_int",
            };
            return format!("{}({})?", helper, self.expr(arg));
        }
        // `array_push` and `array_len` lower to these runtime names; a `Vec`
        // method is the Blood form, and it needs no borrow convention.
        if callee == "nova_array_push" {
            if let [array, value] = args {
                return format!("{}.push({})", self.expr(array), self.expr(value));
            }
        }
        if callee == "nova_array_len" {
            if let Some(array) = args.first() {
                return format!("{}.len().to_i64()", self.expr(array));
            }
        }
        let values: Vec<String> = args
            .iter()
            .enumerate()
            .map(|(index, arg)| {
                let value = self.expr(arg);
                // Blood makes the borrow explicit at the call site too.
                if self
                    .mut_params
                    .get(callee)
                    .is_some_and(|set| set.contains(&index))
                {
                    format!("mut {}", value)
                } else {
                    value
                }
            })
            .collect();
        let call = format!("{}({})", safe_identifier(callee), values.join(", "));
        // `?` only on a call to a function that declares the effect pair.
        if self.printing.contains(callee) {
            format!("{}?", call)
        } else {
            call
        }
    }

    /// The NOVA type of a `print` argument. `string` picks the string helper,
    /// `bool` the bool one, everything else the integer one.
    fn print_kind(&self, expr: &SirExpr) -> &'static str {
        match self.infer_type(expr).as_str() {
            "string" | "String" | "str" => "string",
            "bool" => "bool",
            "float" | "f32" | "f64" => "float",
            _ => "int",
        }
    }

    /// A closure value: the variant of its signature's enum that carries this
    /// closure's environment and its lifted function.
    fn closure_value(&self, name: &str, env: Option<&SirExpr>, signature: &str) -> String {
        let enum_name = if signature.is_empty() {
            self.closure_enums
                .iter()
                .find(|(_, names)| names.iter().any(|(n, _)| n == name))
                .map(|(sig, _)| closure_enum_name(sig))
                .unwrap_or_else(|| "__NovaClosure".to_string())
        } else {
            closure_enum_name(signature)
        };
        let (index, has_env) = self
            .closure_enums
            .values()
            .flat_map(|names| names.iter().enumerate())
            .find(|(_, (n, _))| n == name)
            .map(|(index, (_, has_env))| (index, *has_env))
            .unwrap_or((0, false));
        let code = self.code_pointer(name, has_env);
        match (env, has_env) {
            (Some(env), true) => format!(
                "{}.V{} {{ env: {}, code: {} }}",
                enum_name,
                index,
                self.expr(env),
                code
            ),
            _ => format!("{}.V{} {{ code: {} }}", enum_name, index, code),
        }
    }

    /// The code pointer stored in a variant.
    ///
    /// Blood refuses a named function that declares `needs { .. }` as a code
    /// pointer (`second_class_closure`) and asks for a closure literal instead —
    /// a lifted closure whose body prints is exactly that case.
    fn code_pointer(&self, name: &str, has_env: bool) -> String {
        if !self.printing.contains(name) {
            return name.to_string();
        }
        let mut params: Vec<String> = Vec::new();
        if has_env {
            params.push("__e".to_string());
        }
        let declared = self.fn_params.get(name).cloned().unwrap_or_default();
        for index in 0..declared.len() {
            params.push(format!("p{index}"));
        }
        format!("{{ {} => {}({}) }}", params.join(", "), name, params.join(", "))
    }

    /// `{ let y: i64 = 3; (y + 4) }` — Blood's block expression, on one line.
    ///
    /// `validate` has already refused anything but `let` and expression
    /// statements, so nothing here needs the multi-line emitter.
    fn block_expr(&self, stmts: &[SirStatement], tail: Option<&SirExpr>) -> String {
        let mut parts: Vec<String> = Vec::new();
        for stmt in stmts {
            match stmt.peel() {
                SirStatement::Let { name, typ, value } => {
                    let declared = typ.clone().unwrap_or_else(|| self.infer_type(value));
                    parts.push(format!(
                        "let {}: {} = {}",
                        name,
                        self.blood_type(&declared),
                        self.expr(value)
                    ));
                }
                SirStatement::Expr(expr) => parts.push(self.expr(expr)),
                _ => {}
            }
        }
        if let Some(tail) = tail {
            parts.push(self.expr(tail));
        }
        format!("{{ {} }}", parts.join("; "))
    }

    /// A NOVA type name in Blood: an array is a `Vec<i64>`, a struct keeps its name.
    fn blood_type(&self, typ: &str) -> String {
        let base = typ.trim();
        if base.starts_with("fn(") {
            return closure_enum_name(base);
        }
        if is_array_type(base) {
            return "Vec<i64>".to_string();
        }
        if self.structs.contains(base) {
            return base.to_string();
        }
        blood_type_name(base)
    }

    /// A Blood index is a `u64`; NOVA's is an `int`.
    fn index_expr(&self, index: &SirExpr) -> String {
        match index {
            SirExpr::Literal(SirLiteral::Int(n)) => n.to_string(),
            other => format!("{}.to_u64()", self.expr(other)),
        }
    }

    /// The NOVA type of an expression, as far as the SIR and the bindings say.
    ///
    /// SIR carries the static type only on a `Typed` node; for the rest this
    /// follows literals, comparisons, `!`, and the declared type of a binding or
    /// a return type.
    fn infer_type(&self, expr: &SirExpr) -> String {
        match expr {
            SirExpr::Literal(lit) => match lit {
                SirLiteral::Int(_) => "int",
                SirLiteral::Bool(_) => "bool",
                SirLiteral::Float(_) => "float",
                SirLiteral::String(_) => "string",
                _ => "int",
            }
            .to_string(),
            SirExpr::Var(name) => self
                .local_types
                .get(name)
                .cloned()
                .unwrap_or_else(|| "int".to_string()),
            SirExpr::BinOp { op, left, right } => match op {
                SirBinOp::Eq
                | SirBinOp::Ne
                | SirBinOp::Lt
                | SirBinOp::Le
                | SirBinOp::Gt
                | SirBinOp::Ge
                | SirBinOp::And
                | SirBinOp::Or => "bool".to_string(),
                // Arithmetic follows its operands, so a float operand makes the
                // result a float — the same rule the C backend prints by.
                _ => {
                    if self.infer_type(left) == "float" || self.infer_type(right) == "float" {
                        "float".to_string()
                    } else {
                        "int".to_string()
                    }
                }
            },
            SirExpr::UnaryOp { op, .. } => match op {
                SirUnOp::Not => "bool".to_string(),
                SirUnOp::Neg => "int".to_string(),
            },
            SirExpr::Call { callee, .. } => {
                if callee == "print" || callee == "println" {
                    "void".to_string()
                } else {
                    self.return_types
                        .get(callee)
                        .cloned()
                        .unwrap_or_else(|| "int".to_string())
                }
            }
            SirExpr::Typed { typ, .. } => typ.clone(),
            SirExpr::Block(_, Some(tail)) => self.infer_type(tail),
            SirExpr::Typed { typ, .. } if typ.starts_with("fn(") => typ.clone(),
            SirExpr::CallValue { return_type, .. } => return_type.clone(),
            SirExpr::If { then_expr, .. } => self.infer_type(then_expr),
            SirExpr::Assign { value, .. } => self.infer_type(value),
            SirExpr::Array(_) => "int[]".to_string(),
            SirExpr::Tuple { name, .. } | SirExpr::StructLiteral { name, .. } => name.clone(),
            SirExpr::FieldAccess { .. }
            | SirExpr::Index { .. }
            | SirExpr::IndexAssign { .. } => "int".to_string(),
            _ => "int".to_string(),
        }
    }

    fn writeln(&mut self, line: &str) {
        let indent = "    ".repeat(self.indent_level);
        self.output.push_str(&indent);
        self.output.push_str(line);
        self.output.push('\n');
    }
}

/// Does a reachable function name a global?
fn references_global(program: &SirProgram, reachable: &HashSet<String>) -> bool {
    let globals: HashSet<&str> = program.globals.iter().map(|g| g.name.as_str()).collect();
    let mut names = HashSet::new();
    for function in &program.functions {
        if reachable.contains(&function.name) {
            collect_names(&function.body, &mut names);
        }
    }
    names.iter().any(|name| globals.contains(name.as_str()))
}

fn collect_names(stmts: &[SirStatement], names: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt.peel() {
            SirStatement::Let { value, .. } => collect_names_expr(value, names),
            SirStatement::Expr(expr) => collect_names_expr(expr, names),
            SirStatement::Return(Some(expr)) => collect_names_expr(expr, names),
            SirStatement::Return(None) => {}
            SirStatement::If {
                condition,
                then_block,
                else_block,
            } => {
                collect_names_expr(condition, names);
                collect_names(then_block, names);
                if let Some(else_block) = else_block {
                    collect_names(else_block, names);
                }
            }
            SirStatement::While { condition, body } => {
                collect_names_expr(condition, names);
                collect_names(body, names);
            }
            SirStatement::For { iterable, body, .. } => {
                collect_names_expr(iterable, names);
                collect_names(body, names);
            }
            SirStatement::Switch {
                scrutinee,
                cases,
                default,
            } => {
                collect_names_expr(scrutinee, names);
                for (constant, body) in cases {
                    collect_names_expr(constant, names);
                    collect_names(body, names);
                }
                if let Some(default) = default {
                    collect_names(default, names);
                }
            }
            SirStatement::Block(body) => collect_names(body, names),
            SirStatement::Break | SirStatement::Continue => {}
            SirStatement::Spanned(inner, _) => {
                collect_names(std::slice::from_ref(inner.as_ref()), names)
            }
        }
    }
}

fn collect_names_expr(expr: &SirExpr, names: &mut HashSet<String>) {
    match expr {
        SirExpr::Var(name) => {
            names.insert(name.clone());
        }
        SirExpr::Assign { target, value } => {
            names.insert(target.clone());
            collect_names_expr(value, names);
        }
        SirExpr::BinOp { left, right, .. } => {
            collect_names_expr(left, names);
            collect_names_expr(right, names);
        }
        SirExpr::UnaryOp { operand, .. } => collect_names_expr(operand, names),
        SirExpr::Typed { expr, .. }
        | SirExpr::Cast { value: expr, .. }
        | SirExpr::AddressOf(expr)
        | SirExpr::Deref(expr) => collect_names_expr(expr, names),
        SirExpr::Call { args, .. } => {
            for arg in args {
                collect_names_expr(arg, names);
            }
        }
        SirExpr::If {
            condition,
            then_expr,
            else_expr,
        } => {
            collect_names_expr(condition, names);
            collect_names_expr(then_expr, names);
            if let Some(else_expr) = else_expr {
                collect_names_expr(else_expr, names);
            }
        }
        SirExpr::Block(stmts, tail) => {
            collect_names(stmts, names);
            if let Some(tail) = tail {
                collect_names_expr(tail, names);
            }
        }
        SirExpr::Array(items) | SirExpr::Tuple { items, .. } => {
            for item in items {
                collect_names_expr(item, names);
            }
        }
        SirExpr::Index { array, index } => {
            collect_names_expr(array, names);
            collect_names_expr(index, names);
        }
        SirExpr::IndexAssign {
            array,
            index,
            value,
        } => {
            collect_names_expr(array, names);
            collect_names_expr(index, names);
            collect_names_expr(value, names);
        }
        SirExpr::StringSlice { value, start, end } => {
            collect_names_expr(value, names);
            collect_names_expr(start, names);
            collect_names_expr(end, names);
        }
        SirExpr::FieldAssign { object, value, .. } => {
            collect_names_expr(object, names);
            collect_names_expr(value, names);
        }
        SirExpr::StructLiteral { fields, .. } => {
            for (_, value) in fields {
                collect_names_expr(value, names);
            }
        }
        SirExpr::FieldAccess { object, .. } => collect_names_expr(object, names),
        SirExpr::Closure { env, .. } => {
            if let Some(env) = env {
                collect_names_expr(env, names);
            }
        }
        SirExpr::CallValue { callee, args, .. } => {
            collect_names_expr(callee, names);
            for arg in args {
                collect_names_expr(arg, names);
            }
        }
        SirExpr::Literal(_) | SirExpr::EnvAccess { .. } | SirExpr::SizeOf(_) => {}
    }
}

fn is_entry(name: &str) -> bool {
    name == "main" || name == "__main"
}

fn is_void(typ: &str) -> bool {
    matches!(typ, "void" | "()" | "" | "!" | "unit")
}

fn is_int(typ: &str) -> bool {
    matches!(typ, "int" | "i32" | "i64")
}

/// The enum one closure signature is carried by.
///
/// Blood stores a function value only as a `fn(T) -> R` pointer that captures
/// nothing, so a NOVA closure — which captures through a generated environment
/// struct — is a variant of an enum: the environment and the pointer together.
/// One enum per signature, because two signatures cannot share a variant type.
fn closure_enum_name(signature: &str) -> String {
    let mut name = String::from("__NovaClosure");
    for ch in signature.chars() {
        if ch.is_ascii_alphanumeric() {
            name.push(ch);
        } else if !name.ends_with('_') {
            name.push('_');
        }
    }
    name
}

/// A NOVA type name in Blood: an array is a `Vec<i64>`, a struct keeps its name.
fn blood_type_name(typ: &str) -> String {
    match typ.trim() {
        "int" | "i32" | "i64" => "i64",
        "bool" => "bool",
        "float" | "f32" | "f64" => "f64",
        "string" | "String" | "str" => "str",
        "void" | "()" => "()",
        _ => "i64",
    }
    .to_string()
}

/// A float literal Blood reads as a float.
///
/// Blood has no literal suffix and no `as`, and `2` in a float slot is still an
/// integer literal (`untyped_literal`), so a whole number is written `2.0`.
fn float_literal(value: f64) -> String {
    let text = format!("{}", value);
    if text.contains('.') || text.contains('e') || text.contains('E') {
        text
    } else {
        format!("{}.0", text)
    }
}

fn is_array_type(typ: &str) -> bool {
    let base = typ.trim();
    base.contains('[') || base.eq_ignore_ascii_case("array")
}

/// A builtin call this backend has an inline form for.
fn is_supported_builtin(callee: &str) -> bool {
    matches!(callee, "nova_array_push" | "nova_array_len")
}

/// A parameter or return type this backend can spell. An array is not one: it
/// is a borrow convention Blood makes explicit, and that is its own batch.
fn is_supported_type(typ: &str, structs: &HashSet<&str>) -> bool {
    let base = typ.trim();
    if base.starts_with("fn(") {
        return true;
    }
    if is_array_type(base) {
        return false;
    }
    if structs.contains(base) {
        return true;
    }
    matches!(
        base,
        "int" | "i32" | "i64" | "bool" | "float" | "f32" | "f64" | "string" | "String" | "str"
            | "void" | "()"
    )
}

fn binary_op(op: &SirBinOp) -> &'static str {
    match op {
        SirBinOp::Add => "+",
        SirBinOp::Sub => "-",
        SirBinOp::Mul => "*",
        SirBinOp::Div => "/",
        SirBinOp::Mod => "%",
        SirBinOp::Eq => "==",
        SirBinOp::Ne => "!=",
        SirBinOp::Lt => "<",
        SirBinOp::Le => "<=",
        SirBinOp::Gt => ">",
        SirBinOp::Ge => ">=",
        SirBinOp::And => "&&",
        SirBinOp::Or => "||",
        // `validate` refuses a range; this is unreachable.
        SirBinOp::Range => "..",
    }
}

/// Which parameters of each function an array is mutated through.
///
/// Blood makes the borrow explicit in both directions: a parameter a function
/// writes through must be declared `mut v: Vec<i64>` **and** the call site must
/// pass `mut x`, while a parameter that is only read must be neither
/// (`convention_mismatch`). So the emitter has to know the answer per function
/// and per parameter, and the answer includes a parameter that is only handed
/// on to a function that mutates it.
fn mutated_params(program: &SirProgram) -> HashMap<String, HashSet<usize>> {
    let mut mutated: HashMap<String, HashSet<usize>> = program
        .functions
        .iter()
        .map(|f| (f.name.clone(), HashSet::new()))
        .collect();

    loop {
        let mut changed = false;
        for function in &program.functions {
            let params: Vec<&str> = function.params.iter().map(|p| p.name.as_str()).collect();
            let mut found: HashSet<usize> = HashSet::new();
            collect_mutated(&function.body, &params, &mutated, &mut found);
            let entry = mutated.entry(function.name.clone()).or_default();
            for index in found {
                if entry.insert(index) {
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    mutated
}

/// The parameter an expression names, through the `&`/`*` markers the lowerer
/// wraps around an array argument.
fn param_index(expr: &SirExpr, params: &[&str]) -> Option<usize> {
    match expr {
        SirExpr::Typed { expr, .. }
        | SirExpr::AddressOf(expr)
        | SirExpr::Deref(expr) => param_index(expr, params),
        SirExpr::Var(name) => params.iter().position(|param| param == name),
        _ => None,
    }
}

fn collect_mutated(
    stmts: &[SirStatement],
    params: &[&str],
    known: &HashMap<String, HashSet<usize>>,
    out: &mut HashSet<usize>,
) {
    for stmt in stmts {
        match stmt.peel() {
            SirStatement::Let { value, .. } => collect_mutated_expr(value, params, known, out),
            SirStatement::Expr(expr) => collect_mutated_expr(expr, params, known, out),
            SirStatement::Return(Some(expr)) => collect_mutated_expr(expr, params, known, out),
            SirStatement::Return(None) => {}
            SirStatement::If {
                condition,
                then_block,
                else_block,
            } => {
                collect_mutated_expr(condition, params, known, out);
                collect_mutated(then_block, params, known, out);
                if let Some(else_block) = else_block {
                    collect_mutated(else_block, params, known, out);
                }
            }
            SirStatement::While { condition, body } => {
                collect_mutated_expr(condition, params, known, out);
                collect_mutated(body, params, known, out);
            }
            SirStatement::For { iterable, body, .. } => {
                collect_mutated_expr(iterable, params, known, out);
                collect_mutated(body, params, known, out);
            }
            SirStatement::Switch {
                scrutinee,
                cases,
                default,
            } => {
                collect_mutated_expr(scrutinee, params, known, out);
                for (constant, body) in cases {
                    collect_mutated_expr(constant, params, known, out);
                    collect_mutated(body, params, known, out);
                }
                if let Some(default) = default {
                    collect_mutated(default, params, known, out);
                }
            }
            SirStatement::Block(body) => collect_mutated(body, params, known, out),
            SirStatement::Break | SirStatement::Continue => {}
            SirStatement::Spanned(inner, _) => {
                collect_mutated(std::slice::from_ref(inner.as_ref()), params, known, out)
            }
        }
    }
}

fn collect_mutated_expr(
    expr: &SirExpr,
    params: &[&str],
    known: &HashMap<String, HashSet<usize>>,
    out: &mut HashSet<usize>,
) {
    match expr {
        // Writing through an index mutates the array it indexes.
        SirExpr::IndexAssign {
            array,
            index,
            value,
        } => {
            if let Some(slot) = param_index(array, params) {
                out.insert(slot);
            }
            collect_mutated_expr(array, params, known, out);
            collect_mutated_expr(index, params, known, out);
            collect_mutated_expr(value, params, known, out);
        }
        SirExpr::Call { callee, args } => {
            if matches!(
                callee.as_str(),
                "nova_array_push" | "nova_array_pop" | "nova_array_set"
            ) {
                if let Some(array) = args.first() {
                    if let Some(slot) = param_index(array, params) {
                        out.insert(slot);
                    }
                }
            }
            // Passing a parameter on to a function that mutates it mutates it here too.
            if let Some(written) = known.get(callee.as_str()) {
                for (index, arg) in args.iter().enumerate() {
                    if written.contains(&index) {
                        if let Some(slot) = param_index(arg, params) {
                            out.insert(slot);
                        }
                    }
                }
            }
            for arg in args {
                collect_mutated_expr(arg, params, known, out);
            }
        }
        SirExpr::BinOp { left, right, .. } => {
            collect_mutated_expr(left, params, known, out);
            collect_mutated_expr(right, params, known, out);
        }
        SirExpr::UnaryOp { operand, .. } => collect_mutated_expr(operand, params, known, out),
        SirExpr::Typed { expr, .. }
        | SirExpr::Cast { value: expr, .. }
        | SirExpr::AddressOf(expr)
        | SirExpr::Deref(expr)
        | SirExpr::Assign { value: expr, .. } => collect_mutated_expr(expr, params, known, out),
        SirExpr::If {
            condition,
            then_expr,
            else_expr,
        } => {
            collect_mutated_expr(condition, params, known, out);
            collect_mutated_expr(then_expr, params, known, out);
            if let Some(else_expr) = else_expr {
                collect_mutated_expr(else_expr, params, known, out);
            }
        }
        SirExpr::Block(stmts, tail) => {
            collect_mutated(stmts, params, known, out);
            if let Some(tail) = tail {
                collect_mutated_expr(tail, params, known, out);
            }
        }
        SirExpr::Array(items) | SirExpr::Tuple { items, .. } => {
            for item in items {
                collect_mutated_expr(item, params, known, out);
            }
        }
        SirExpr::Index { array, index } => {
            collect_mutated_expr(array, params, known, out);
            collect_mutated_expr(index, params, known, out);
        }
        SirExpr::StringSlice { value, start, end } => {
            collect_mutated_expr(value, params, known, out);
            collect_mutated_expr(start, params, known, out);
            collect_mutated_expr(end, params, known, out);
        }
        SirExpr::FieldAssign { object, value, .. } => {
            collect_mutated_expr(object, params, known, out);
            collect_mutated_expr(value, params, known, out);
        }
        SirExpr::StructLiteral { fields, .. } => {
            for (_, value) in fields {
                collect_mutated_expr(value, params, known, out);
            }
        }
        SirExpr::FieldAccess { object, .. } => collect_mutated_expr(object, params, known, out),
        SirExpr::Closure { env, .. } => {
            if let Some(env) = env {
                collect_mutated_expr(env, params, known, out);
            }
        }
        SirExpr::CallValue { callee, args, .. } => {
            collect_mutated_expr(callee, params, known, out);
            for arg in args {
                collect_mutated_expr(arg, params, known, out);
            }
        }
        SirExpr::Literal(_) | SirExpr::Var(_) | SirExpr::EnvAccess { .. } | SirExpr::SizeOf(_) => {}
    }
}

/// Every closure expression, grouped by its signature.
///
/// The signature is the `fn(..) -> ..` string the lowerer writes on the `Typed`
/// node around the closure, and the same string the call site rebuilds from the
/// `CallValue`'s parameter types and return type.
fn collect_closures(program: &SirProgram) -> HashMap<String, Vec<String>> {
    let mut enums: HashMap<String, Vec<String>> = HashMap::new();
    for function in &program.functions {
        collect_closures_stmts(&function.body, &mut enums);
    }
    enums
}

fn collect_closures_stmts(stmts: &[SirStatement], enums: &mut HashMap<String, Vec<String>>) {
    for stmt in stmts {
        match stmt.peel() {
            SirStatement::Let { value, .. } => collect_closures_expr(value, enums),
            SirStatement::Expr(expr) => collect_closures_expr(expr, enums),
            SirStatement::Return(Some(expr)) => collect_closures_expr(expr, enums),
            SirStatement::Return(None) => {}
            SirStatement::If {
                condition,
                then_block,
                else_block,
            } => {
                collect_closures_expr(condition, enums);
                collect_closures_stmts(then_block, enums);
                if let Some(else_block) = else_block {
                    collect_closures_stmts(else_block, enums);
                }
            }
            SirStatement::While { condition, body } => {
                collect_closures_expr(condition, enums);
                collect_closures_stmts(body, enums);
            }
            SirStatement::For { iterable, body, .. } => {
                collect_closures_expr(iterable, enums);
                collect_closures_stmts(body, enums);
            }
            SirStatement::Switch {
                scrutinee,
                cases,
                default,
            } => {
                collect_closures_expr(scrutinee, enums);
                for (constant, body) in cases {
                    collect_closures_expr(constant, enums);
                    collect_closures_stmts(body, enums);
                }
                if let Some(default) = default {
                    collect_closures_stmts(default, enums);
                }
            }
            SirStatement::Block(body) => collect_closures_stmts(body, enums),
            SirStatement::Break | SirStatement::Continue => {}
            SirStatement::Spanned(inner, _) => {
                collect_closures_stmts(std::slice::from_ref(inner.as_ref()), enums)
            }
        }
    }
}

fn collect_closures_expr(expr: &SirExpr, enums: &mut HashMap<String, Vec<String>>) {
    match expr {
        SirExpr::Typed { expr, typ } => {
            if let SirExpr::Closure { name, .. } = expr.as_ref() {
                if typ.starts_with("fn(") {
                    let names = enums.entry(typ.clone()).or_default();
                    if !names.contains(name) {
                        names.push(name.clone());
                    }
                }
            }
            collect_closures_expr(expr, enums);
        }
        SirExpr::Closure { env, .. } => {
            if let Some(env) = env {
                collect_closures_expr(env, enums);
            }
        }
        SirExpr::CallValue { callee, args, .. } => {
            collect_closures_expr(callee, enums);
            for arg in args {
                collect_closures_expr(arg, enums);
            }
        }
        SirExpr::BinOp { left, right, .. } => {
            collect_closures_expr(left, enums);
            collect_closures_expr(right, enums);
        }
        SirExpr::UnaryOp { operand, .. } => collect_closures_expr(operand, enums),
        SirExpr::Cast { value, .. }
        | SirExpr::AddressOf(value)
        | SirExpr::Deref(value)
        | SirExpr::Assign { value, .. } => collect_closures_expr(value, enums),
        SirExpr::Call { args, .. } => {
            for arg in args {
                collect_closures_expr(arg, enums);
            }
        }
        SirExpr::If {
            condition,
            then_expr,
            else_expr,
        } => {
            collect_closures_expr(condition, enums);
            collect_closures_expr(then_expr, enums);
            if let Some(else_expr) = else_expr {
                collect_closures_expr(else_expr, enums);
            }
        }
        SirExpr::Block(stmts, tail) => {
            collect_closures_stmts(stmts, enums);
            if let Some(tail) = tail {
                collect_closures_expr(tail, enums);
            }
        }
        SirExpr::Array(items) | SirExpr::Tuple { items, .. } => {
            for item in items {
                collect_closures_expr(item, enums);
            }
        }
        SirExpr::Index { array, index } => {
            collect_closures_expr(array, enums);
            collect_closures_expr(index, enums);
        }
        SirExpr::IndexAssign {
            array,
            index,
            value,
        } => {
            collect_closures_expr(array, enums);
            collect_closures_expr(index, enums);
            collect_closures_expr(value, enums);
        }
        SirExpr::StringSlice { value, start, end } => {
            collect_closures_expr(value, enums);
            collect_closures_expr(start, enums);
            collect_closures_expr(end, enums);
        }
        SirExpr::FieldAssign { object, value, .. } => {
            collect_closures_expr(object, enums);
            collect_closures_expr(value, enums);
        }
        SirExpr::StructLiteral { fields, .. } => {
            for (_, value) in fields {
                collect_closures_expr(value, enums);
            }
        }
        SirExpr::FieldAccess { object, .. } => collect_closures_expr(object, enums),
        SirExpr::Literal(_)
        | SirExpr::Var(_)
        | SirExpr::EnvAccess { .. }
        | SirExpr::SizeOf(_) => {}
    }
}

/// The functions that touch a global, directly or through a call.
///
/// A global is a service here, and Blood checks `needs` at the call site like
/// every other effect: a function calling one that needs `__NovaGlobals` has to
/// declare the same row.
fn global_functions(program: &SirProgram) -> HashSet<String> {
    if program.globals.is_empty() {
        return HashSet::new();
    }
    let globals: HashSet<&str> = program.globals.iter().map(|g| g.name.as_str()).collect();
    let mut touches: HashSet<String> = HashSet::new();
    let mut callees: HashMap<String, HashSet<String>> = HashMap::new();
    for function in &program.functions {
        let mut names = HashSet::new();
        collect_names(&function.body, &mut names);
        if names.iter().any(|name| globals.contains(name.as_str())) {
            touches.insert(function.name.clone());
        }
        let mut calls = HashSet::new();
        collect_calls(&function.body, &mut calls);
        callees.insert(function.name.clone(), calls);
    }
    loop {
        let mut changed = false;
        for (name, calls) in &callees {
            if touches.contains(name) {
                continue;
            }
            if calls.iter().any(|callee| touches.contains(callee)) {
                touches.insert(name.clone());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    touches
}

/// The functions that can reach `print`, directly or through a call.
///
/// Blood checks effects at the call site: a function calling one that declares
/// `needs { std.sys.Stdio } fails { std.sys.IoError }` has to declare the same
/// pair and write `?`. Emitting the pair on a function that cannot reach `print`
/// would be a claim the program does not need to make, so this is computed from
/// the call graph rather than assumed.
fn printing_functions(program: &SirProgram) -> HashSet<String> {
    let mut callees: HashMap<&str, HashSet<String>> = HashMap::new();
    for function in &program.functions {
        let mut names = HashSet::new();
        collect_calls(&function.body, &mut names);
        callees.insert(function.name.as_str(), names);
    }

    let mut printing: HashSet<String> = HashSet::new();
    loop {
        let mut changed = false;
        for (name, calls) in &callees {
            if printing.contains(*name) {
                continue;
            }
            let direct = calls.contains("print") || calls.contains("println");
            let indirect = calls.iter().any(|callee| printing.contains(callee));
            if direct || indirect {
                printing.insert(name.to_string());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    printing
}

fn collect_calls(stmts: &[SirStatement], calls: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt.peel() {
            SirStatement::Let { value, .. } => collect_calls_expr(value, calls),
            SirStatement::Expr(expr) => collect_calls_expr(expr, calls),
            SirStatement::Return(Some(expr)) => collect_calls_expr(expr, calls),
            SirStatement::Return(None) => {}
            SirStatement::If {
                condition,
                then_block,
                else_block,
            } => {
                collect_calls_expr(condition, calls);
                collect_calls(then_block, calls);
                if let Some(else_block) = else_block {
                    collect_calls(else_block, calls);
                }
            }
            SirStatement::While { condition, body } => {
                collect_calls_expr(condition, calls);
                collect_calls(body, calls);
            }
            SirStatement::For { iterable, body, .. } => {
                collect_calls_expr(iterable, calls);
                collect_calls(body, calls);
            }
            SirStatement::Switch {
                scrutinee,
                cases,
                default,
            } => {
                collect_calls_expr(scrutinee, calls);
                for (constant, body) in cases {
                    collect_calls_expr(constant, calls);
                    collect_calls(body, calls);
                }
                if let Some(default) = default {
                    collect_calls(default, calls);
                }
            }
            SirStatement::Block(body) => collect_calls(body, calls),
            SirStatement::Break | SirStatement::Continue => {}
            SirStatement::Spanned(inner, _) => {
                collect_calls(std::slice::from_ref(inner.as_ref()), calls)
            }
        }
    }
}

fn collect_calls_expr(expr: &SirExpr, calls: &mut HashSet<String>) {
    match expr {
        SirExpr::Call { callee, args } => {
            calls.insert(callee.clone());
            for arg in args {
                collect_calls_expr(arg, calls);
            }
        }
        SirExpr::BinOp { left, right, .. } => {
            collect_calls_expr(left, calls);
            collect_calls_expr(right, calls);
        }
        SirExpr::UnaryOp { operand, .. } => collect_calls_expr(operand, calls),
        SirExpr::Typed { expr, .. }
        | SirExpr::Cast { value: expr, .. }
        | SirExpr::AddressOf(expr)
        | SirExpr::Deref(expr)
        | SirExpr::Assign { value: expr, .. } => collect_calls_expr(expr, calls),
        SirExpr::If {
            condition,
            then_expr,
            else_expr,
        } => {
            collect_calls_expr(condition, calls);
            collect_calls_expr(then_expr, calls);
            if let Some(else_expr) = else_expr {
                collect_calls_expr(else_expr, calls);
            }
        }
        SirExpr::Block(stmts, tail) => {
            collect_calls(stmts, calls);
            if let Some(tail) = tail {
                collect_calls_expr(tail, calls);
            }
        }
        SirExpr::Array(items) | SirExpr::Tuple { items, .. } => {
            for item in items {
                collect_calls_expr(item, calls);
            }
        }
        SirExpr::Index { array, index } => {
            collect_calls_expr(array, calls);
            collect_calls_expr(index, calls);
        }
        SirExpr::IndexAssign {
            array,
            index,
            value,
        } => {
            collect_calls_expr(array, calls);
            collect_calls_expr(index, calls);
            collect_calls_expr(value, calls);
        }
        SirExpr::StringSlice { value, start, end } => {
            collect_calls_expr(value, calls);
            collect_calls_expr(start, calls);
            collect_calls_expr(end, calls);
        }
        SirExpr::FieldAssign { object, value, .. } => {
            collect_calls_expr(object, calls);
            collect_calls_expr(value, calls);
        }
        SirExpr::StructLiteral { fields, .. } => {
            for (_, value) in fields {
                collect_calls_expr(value, calls);
            }
        }
        SirExpr::FieldAccess { object, .. } => collect_calls_expr(object, calls),
        SirExpr::Closure { env, .. } => {
            if let Some(env) = env {
                collect_calls_expr(env, calls);
            }
        }
        SirExpr::CallValue { callee, args, .. } => {
            collect_calls_expr(callee, calls);
            for arg in args {
                collect_calls_expr(arg, calls);
            }
        }
        SirExpr::Literal(_) | SirExpr::Var(_) | SirExpr::EnvAccess { .. } | SirExpr::SizeOf(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nova_common::sir::*;
    use nova_common::Span;

    fn function(name: &str, return_type: &str, body: Vec<SirStatement>) -> SirFunction {
        SirFunction {
            name: name.to_string(),
            params: vec![],
            return_type: Some(return_type.to_string()),
            body,
            span: Span::default(),
            env_type: None,
        }
    }

    fn program(functions: Vec<SirFunction>) -> SirProgram {
        SirProgram {
            functions,
            globals: vec![],
            structs: vec![],
        }
    }

    #[test]
    fn prints_an_int_through_the_helper() {
        let source = program(vec![
            function(
                "main",
                "int",
                vec![
                    SirStatement::Expr(SirExpr::Call {
                        callee: "print".to_string(),
                        args: vec![SirExpr::Literal(SirLiteral::Int(7))],
                    }),
                    SirStatement::Return(Some(SirExpr::Literal(SirLiteral::Int(0)))),
                ],
            ),
        ]);

        let code = BloodBackend::new().generate(&source);
        assert!(code.contains("__nova_print_int(7)?"), "{code}");
        // The entry point is renamed and wrapped: Blood's `main` returns `u8`.
        assert!(code.contains("fn __nova_main() -> i64 needs { std.sys.Stdio } fails { std.sys.IoError } {"), "{code}");
        assert!(code.contains("pub fn main() -> u8 needs { std.sys.Stdio } fails { std.sys.IoError } {"), "{code}");
        assert!(code.contains("__nova_main()?.to_u8()"), "{code}");
    }

    #[test]
    fn a_function_that_cannot_reach_print_carries_no_effect_clause() {
        let source = program(vec![
            SirFunction {
                name: "add".to_string(),
                params: vec![
                    SirParam {
                        name: "a".to_string(),
                        typ: "int".to_string(),
                    },
                    SirParam {
                        name: "b".to_string(),
                        typ: "int".to_string(),
                    },
                ],
                return_type: Some("int".to_string()),
                body: vec![SirStatement::Return(Some(SirExpr::BinOp {
                    left: Box::new(SirExpr::Var("a".to_string())),
                    op: SirBinOp::Add,
                    right: Box::new(SirExpr::Var("b".to_string())),
                }))],
                span: Span::default(),
                env_type: None,
            },
            function(
                "main",
                "void",
                vec![SirStatement::Expr(SirExpr::Call {
                    callee: "add".to_string(),
                    args: vec![
                        SirExpr::Literal(SirLiteral::Int(1)),
                        SirExpr::Literal(SirLiteral::Int(2)),
                    ],
                })],
            ),
        ]);

        let code = BloodBackend::new().generate(&source);
        assert!(code.contains("fn add(a: i64, b: i64) -> i64 {"), "{code}");
        assert!(code.contains("add(1, 2)"), "{code}");
        assert!(!code.contains("add(1, 2)?"), "{code}");
    }

    #[test]
    fn a_binding_carries_the_type_its_slot_needs() {
        let source = program(vec![function(
            "main",
            "void",
            vec![SirStatement::Let {
                name: "x".to_string(),
                typ: None,
                value: SirExpr::Literal(SirLiteral::Int(0)),
            }],
        )]);

        let code = BloodBackend::new().generate(&source);
        // Blood refuses `let x = 0` (`untyped_literal`): the slot has to say.
        assert!(code.contains("let x: i64 = 0"), "{code}");
    }

    #[test]
    fn returning_a_string_parameter_clones_it() {
        let source = program(vec![
            SirFunction {
                name: "title_of".to_string(),
                params: vec![SirParam {
                    name: "site".to_string(),
                    typ: "string".to_string(),
                }],
                return_type: Some("string".to_string()),
                body: vec![SirStatement::Return(Some(SirExpr::Var("site".to_string())))],
                span: Span::default(),
                env_type: None,
            },
            function(
                "main",
                "int",
                vec![
                    // `title_of` has to be reachable from the entry point or it is
                    // not emitted at all.
                    SirStatement::Expr(SirExpr::Call {
                        callee: "title_of".to_string(),
                        args: vec![SirExpr::Literal(SirLiteral::String("NOVA".to_string()))],
                    }),
                    SirStatement::Return(Some(SirExpr::Literal(SirLiteral::Int(0)))),
                ],
            ),
        ]);

        let code = BloodBackend::new().generate(&source);
        // A Blood parameter is a read borrow: returning it needs `.clone()`.
        assert!(code.contains("return site.clone()"), "{code}");
    }

    #[test]
    fn an_array_literal_is_a_vec_block_expression() {
        let source = program(vec![function(
            "main",
            "int",
            vec![
                SirStatement::Let {
                    name: "values".to_string(),
                    typ: None,
                    value: SirExpr::Array(vec![
                        SirExpr::Literal(SirLiteral::Int(1)),
                        SirExpr::Literal(SirLiteral::Int(2)),
                    ]),
                },
                SirStatement::Expr(SirExpr::Call {
                    callee: "nova_array_push".to_string(),
                    args: vec![
                        SirExpr::Var("values".to_string()),
                        SirExpr::Literal(SirLiteral::Int(3)),
                    ],
                }),
                SirStatement::Expr(SirExpr::Call {
                    callee: "print".to_string(),
                    args: vec![SirExpr::Call {
                        callee: "nova_array_len".to_string(),
                        args: vec![SirExpr::Var("values".to_string())],
                    }],
                }),
                SirStatement::Return(Some(SirExpr::Literal(SirLiteral::Int(0)))),
            ],
        )]);

        let code = BloodBackend::new().generate(&source);
        assert!(code.contains("let values: Vec<i64> = { let __nova_array = Vec.new<i64>(); __nova_array.push(1); __nova_array.push(2); __nova_array }"), "{code}");
        assert!(code.contains("values.push(3)"), "{code}");
        assert!(code.contains("__nova_print_int(values.len().to_i64())?"), "{code}");
    }

    #[test]
    fn a_struct_is_a_struct_and_a_field_is_a_field() {
        let source = SirProgram {
            functions: vec![function(
                "main",
                "int",
                vec![
                    SirStatement::Let {
                        name: "p".to_string(),
                        typ: None,
                        value: SirExpr::StructLiteral {
                            name: "Point".to_string(),
                            fields: vec![
                                ("x".to_string(), SirExpr::Literal(SirLiteral::Int(3))),
                                ("y".to_string(), SirExpr::Literal(SirLiteral::Int(4))),
                            ],
                        },
                    },
                    SirStatement::Expr(SirExpr::FieldAssign {
                        object: Box::new(SirExpr::Var("p".to_string())),
                        field: "y".to_string(),
                        value: Box::new(SirExpr::FieldAccess {
                            object: Box::new(SirExpr::Var("p".to_string())),
                            field: "y".to_string(),
                            struct_type: "Point".to_string(),
                        }),
                        struct_type: "Point".to_string(),
                    }),
                    SirStatement::Return(Some(SirExpr::Literal(SirLiteral::Int(0)))),
                ],
            )],
            globals: vec![],
            structs: vec![SirStruct {
                name: "Point".to_string(),
                fields: vec![
                    SirStructField {
                        name: "x".to_string(),
                        typ: "int".to_string(),
                    },
                    SirStructField {
                        name: "y".to_string(),
                        typ: "int".to_string(),
                    },
                ],
            }],
        };

        let code = BloodBackend::new().generate(&source);
        assert!(code.contains("struct Point {\n    x: i64\n    y: i64\n}"), "{code}");
        assert!(code.contains("Point { x: 3, y: 4 }"), "{code}");
        assert!(code.contains("(p).y = (p).y"), "{code}");
    }

    #[test]
    fn a_float_literal_is_an_f64_and_a_whole_number_keeps_its_point() {
        let source = program(vec![function(
            "main",
            "int",
            vec![
                SirStatement::Let {
                    name: "x".to_string(),
                    typ: Some("float".to_string()),
                    value: SirExpr::Literal(SirLiteral::Float(2.0)),
                },
                SirStatement::Expr(SirExpr::Call {
                    callee: "print".to_string(),
                    args: vec![SirExpr::BinOp {
                        left: Box::new(SirExpr::Var("x".to_string())),
                        op: SirBinOp::Mul,
                        right: Box::new(SirExpr::Literal(SirLiteral::Float(1.5))),
                    }],
                }),
                SirStatement::Return(Some(SirExpr::Literal(SirLiteral::Int(0)))),
            ],
        )]);

        assert_eq!(validate(&source), Ok(()));
        let code = BloodBackend::new().generate(&source);
        // Blood has no literal suffix and no `as`; `2` in a float slot is still an
        // integer literal, so a whole number is written `2.0`.
        assert!(code.contains("let x: f64 = 2.0"), "{code}");
        assert!(code.contains("__nova_print_float((x * 1.5))?"), "{code}");
    }

    #[test]
    fn a_global_is_refused_only_when_a_reachable_function_touches_it() {
        let with_global = |body: Vec<SirStatement>| SirProgram {
            functions: vec![function("main", "void", body)],
            globals: vec![SirGlobal {
                name: "counter".to_string(),
                typ: "int".to_string(),
                init_value: None,
            }],
            structs: vec![],
        };

        // Unused: a `use core;` program pulls in the whole module, globals included.
        let untouched = with_global(vec![]);
        assert_eq!(validate(&untouched), Ok(()));

        // Touched: it is a stateful service — a `service` with one get/set pair
        // per global, a layer holding a mutex-guarded `i64`, and `provide` in main.
        let touched = with_global(vec![SirStatement::Expr(SirExpr::Assign {
            target: "counter".to_string(),
            value: Box::new(SirExpr::Literal(SirLiteral::Int(1))),
        })]);
        assert_eq!(validate(&touched), Ok(()));
        let code = BloodBackend::new().generate(&touched);
        assert!(code.contains("service __NovaGlobals {"), "{code}");
        assert!(code.contains("    fn get_counter() -> i64;"), "{code}");
        assert!(code.contains("layer __NovaGlobals.Live: __NovaGlobals {"), "{code}");
        assert!(code.contains("__NovaGlobals.set_counter(1)"), "{code}");
        assert!(code.contains("fn __nova_main() needs { __NovaGlobals } {"), "{code}");
        assert!(code.contains("provide { __NovaGlobals.Live } {"), "{code}");

        // A global of any other type has no representation: the state is one `i64`.
        let mut string_global = with_global(vec![SirStatement::Expr(SirExpr::Assign {
            target: "counter".to_string(),
            value: Box::new(SirExpr::Literal(SirLiteral::Int(1))),
        })]);
        string_global.globals[0].typ = "string".to_string();
        assert_eq!(validate(&string_global), Err("a global variable"));
    }

    #[test]
    fn a_block_expression_is_one_line() {
        let source = program(vec![function(
            "main",
            "int",
            vec![
                SirStatement::Let {
                    name: "x".to_string(),
                    typ: None,
                    value: SirExpr::Block(
                        vec![SirStatement::Let {
                            name: "y".to_string(),
                            typ: Some("int".to_string()),
                            value: SirExpr::Literal(SirLiteral::Int(3)),
                        }],
                        Some(Box::new(SirExpr::BinOp {
                            left: Box::new(SirExpr::Var("y".to_string())),
                            op: SirBinOp::Add,
                            right: Box::new(SirExpr::Literal(SirLiteral::Int(4))),
                        })),
                    ),
                },
                SirStatement::Return(Some(SirExpr::Literal(SirLiteral::Int(0)))),
            ],
        )]);

        assert_eq!(validate(&source), Ok(()));
        let code = BloodBackend::new().generate(&source);
        assert!(code.contains("let x: i64 = { let y: i64 = 3; (y + 4) }"), "{code}");
    }

    #[test]
    fn validate_refuses_what_the_subset_cannot_express() {
        let char_literal = program(vec![function(
            "main",
            "void",
            vec![SirStatement::Expr(SirExpr::Literal(SirLiteral::Char('x')))],
        )]);
        assert_eq!(validate(&char_literal), Err("a char literal"));

        // An array is a `Vec<i64>`: a float element is refused rather than emitted
        // into a vector of the wrong type.
        let float_array = program(vec![function(
            "main",
            "void",
            vec![SirStatement::Let {
                name: "xs".to_string(),
                typ: None,
                value: SirExpr::Array(vec![SirExpr::Literal(SirLiteral::Float(1.5))]),
            }],
        )]);
        assert_eq!(validate(&float_array), Err("an array whose elements are not int"));

        // A `for` over something that is not a range has no Blood counterpart.
        let loop_ = program(vec![function(
            "main",
            "void",
            vec![SirStatement::For {
                pattern: "i".to_string(),
                iterable: SirExpr::Var("items".to_string()),
                body: vec![],
            }],
        )]);
        assert_eq!(validate(&loop_), Err("a for loop over something that is not a range"));

        // A closure and a closure parameter are accepted: a closure is a variant
        // of the enum for its signature (the environment and the code pointer).
        let closure_param = program(vec![SirFunction {
            name: "main".to_string(),
            params: vec![SirParam {
                name: "f".to_string(),
                typ: "fn(int) -> int".to_string(),
            }],
            return_type: Some("int".to_string()),
            body: vec![],
            span: Span::default(),
            env_type: None,
        }]);
        assert_eq!(validate(&closure_param), Ok(()));
    }

    #[test]
    fn a_closure_is_a_variant_of_its_signature_enum() {
        let source = program(vec![
            SirFunction {
                name: "lifted".to_string(),
                params: vec![SirParam {
                    name: "x".to_string(),
                    typ: "int".to_string(),
                }],
                return_type: Some("int".to_string()),
                body: vec![SirStatement::Return(Some(SirExpr::BinOp {
                    left: Box::new(SirExpr::EnvAccess {
                        env_type: "__Env_0".to_string(),
                        field: "base".to_string(),
                    }),
                    op: SirBinOp::Add,
                    right: Box::new(SirExpr::Var("x".to_string())),
                }))],
                span: Span::default(),
                env_type: Some("__Env_0".to_string()),
            },
            function(
                "main",
                "int",
                vec![
                    SirStatement::Let {
                        name: "f".to_string(),
                        typ: Some("fn(int) -> int".to_string()),
                        value: SirExpr::Typed {
                            expr: Box::new(SirExpr::Closure {
                                name: "lifted".to_string(),
                                env: Some(Box::new(SirExpr::StructLiteral {
                                    name: "__Env_0".to_string(),
                                    fields: vec![(
                                        "base".to_string(),
                                        SirExpr::Literal(SirLiteral::Int(10)),
                                    )],
                                })),
                            }),
                            typ: "fn(int) -> int".to_string(),
                        },
                    },
                    SirStatement::Expr(SirExpr::CallValue {
                        callee: Box::new(SirExpr::Var("f".to_string())),
                        args: vec![SirExpr::Literal(SirLiteral::Int(5))],
                        return_type: "int".to_string(),
                        params: vec!["int".to_string()],
                    }),
                    SirStatement::Return(Some(SirExpr::Literal(SirLiteral::Int(0)))),
                ],
            ),
        ]);

        let mut program = source;
        program.structs = vec![SirStruct {
            name: "__Env_0".to_string(),
            fields: vec![SirStructField {
                name: "base".to_string(),
                typ: "int".to_string(),
            }],
        }];

        assert_eq!(validate(&program), Ok(()));
        let code = BloodBackend::new().generate(&program);
        assert!(code.contains("enum __NovaClosurefn_int_int {"), "{code}");
        assert!(
            code.contains("    V0 { env: __Env_0, code: fn(__Env_0, i64) -> i64 },"),
            "{code}"
        );
        assert!(
            code.contains("__NovaClosurefn_int_int.V0 { env: __Env_0 { base: 10 }, code: lifted }"),
            "{code}"
        );
        assert!(code.contains("match f { .V0 { env, code } => code(env, 5) }"), "{code}");
        assert!(code.contains("fn lifted(__env: __Env_0, x: i64) -> i64 {"), "{code}");
    }

    #[test]
    fn a_mutated_array_parameter_is_declared_and_passed_mut() {
        // fn bump(mut xs: Vec<i64>) { xs[0] = 1 }
        // fn read(xs: Vec<i64>) -> i64 { xs.len() }
        // fn main() { let a = [1]; bump(a); read(a) }
        let source = program(vec![
            SirFunction {
                name: "bump".to_string(),
                params: vec![SirParam {
                    name: "xs".to_string(),
                    typ: "int[]".to_string(),
                }],
                return_type: Some("void".to_string()),
                body: vec![SirStatement::Expr(SirExpr::IndexAssign {
                    array: Box::new(SirExpr::Var("xs".to_string())),
                    index: Box::new(SirExpr::Literal(SirLiteral::Int(0))),
                    value: Box::new(SirExpr::Literal(SirLiteral::Int(1))),
                })],
                span: Span::default(),
                env_type: None,
            },
            SirFunction {
                name: "read".to_string(),
                params: vec![SirParam {
                    name: "xs".to_string(),
                    typ: "int[]".to_string(),
                }],
                return_type: Some("int".to_string()),
                body: vec![SirStatement::Return(Some(SirExpr::Call {
                    callee: "nova_array_len".to_string(),
                    args: vec![SirExpr::Var("xs".to_string())],
                }))],
                span: Span::default(),
                env_type: None,
            },
            function(
                "main",
                "int",
                vec![
                    SirStatement::Let {
                        name: "a".to_string(),
                        typ: None,
                        value: SirExpr::Array(vec![SirExpr::Literal(SirLiteral::Int(1))]),
                    },
                    SirStatement::Expr(SirExpr::Call {
                        callee: "bump".to_string(),
                        args: vec![SirExpr::AddressOf(Box::new(SirExpr::Var("a".to_string())))],
                    }),
                    SirStatement::Expr(SirExpr::Call {
                        callee: "read".to_string(),
                        args: vec![SirExpr::Var("a".to_string())],
                    }),
                    SirStatement::Return(Some(SirExpr::Literal(SirLiteral::Int(0)))),
                ],
            ),
        ]);

        assert_eq!(validate(&source), Ok(()));
        let code = BloodBackend::new().generate(&source);
        // Blood makes the borrow explicit in the signature and at the call site.
        assert!(code.contains("fn bump(mut xs: Vec<i64>) {"), "{code}");
        assert!(code.contains("fn read(xs: Vec<i64>) -> i64 {"), "{code}");
        assert!(code.contains("bump(mut a)"), "{code}");
        assert!(code.contains("read(a)"), "{code}");
        assert!(code.contains("xs[0] = 1"), "{code}");
    }

    #[test]
    fn validate_accepts_the_subset() {
        let source = program(vec![function(
            "main",
            "int",
            vec![
                SirStatement::Let {
                    name: "x".to_string(),
                    typ: Some("int".to_string()),
                    value: SirExpr::Literal(SirLiteral::Int(1)),
                },
                SirStatement::While {
                    condition: SirExpr::BinOp {
                        left: Box::new(SirExpr::Var("x".to_string())),
                        op: SirBinOp::Lt,
                        right: Box::new(SirExpr::Literal(SirLiteral::Int(10))),
                    },
                    body: vec![SirStatement::Expr(SirExpr::Call {
                        callee: "print".to_string(),
                        args: vec![SirExpr::Var("x".to_string())],
                    })],
                },
                SirStatement::Return(Some(SirExpr::Literal(SirLiteral::Int(0)))),
            ],
        )]);

        assert_eq!(validate(&source), Ok(()));
    }
}
