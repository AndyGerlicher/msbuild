//! MSBuild condition grammar and evaluation (port of the semantics of Microsoft.Build.Evaluation.Parser/
//! ConditionEvaluator):
//!   expr   := and ('or' and)*
//!   and    := unary ('and' unary)*
//!   unary  := '!' unary | cmp
//!   cmp    := factor (relop factor)?
//!   factor := '(' expr ')' | func '(' args ')' | 'string' | $(..) | @(..) | %(..) | number | word

use std::cmp::Ordering;

use crate::error::{EvalError, Result};
use crate::escape::unescape;
use crate::expander::{find_close_paren, Expander};
use crate::paths;

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    LParen,
    RParen,
    Comma,
    Not,
    And,
    Or,
    Op(RelOp),
    Str(String),  // quoted: needs expansion
    Expr(String), // unquoted $(..)/@(..)/%(..)/word/number: needs expansion
    Func(String), // function name followed by '('
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum RelOp {
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
}

#[derive(Debug)]
enum Node {
    Or(Box<Node>, Box<Node>),
    And(Box<Node>, Box<Node>),
    Not(Box<Node>),
    Cmp(RelOp, Box<Node>, Box<Node>),
    Func(String, Vec<Node>),
    Leaf(String),
}

fn tokenize(cond: &str) -> Result<Vec<Tok>> {
    let b = cond.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    let err = |msg: &str| EvalError::invalid(format!("Invalid condition \"{cond}\": {msg}"));
    while i < b.len() {
        let c = b[i];
        match c {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'(' => {
                toks.push(Tok::LParen);
                i += 1
            }
            b')' => {
                toks.push(Tok::RParen);
                i += 1
            }
            b',' => {
                toks.push(Tok::Comma);
                i += 1
            }
            b'!' if b.get(i + 1) == Some(&b'=') => {
                toks.push(Tok::Op(RelOp::Ne));
                i += 2
            }
            b'!' => {
                toks.push(Tok::Not);
                i += 1
            }
            b'=' if b.get(i + 1) == Some(&b'=') => {
                toks.push(Tok::Op(RelOp::Eq));
                i += 2
            }
            b'<' if b.get(i + 1) == Some(&b'=') => {
                toks.push(Tok::Op(RelOp::Le));
                i += 2
            }
            b'>' if b.get(i + 1) == Some(&b'=') => {
                toks.push(Tok::Op(RelOp::Ge));
                i += 2
            }
            b'<' => {
                toks.push(Tok::Op(RelOp::Lt));
                i += 1
            }
            b'>' => {
                toks.push(Tok::Op(RelOp::Gt));
                i += 1
            }
            b'\'' | b'"' | b'`' => {
                // Like MSBuild's scanner, item lists inside strings are skipped whole, since transforms and separators
                // contain quotes of their own: '@(X->'%(Y)', ';')'.
                let mut j = i + 1;
                loop {
                    match b.get(j) {
                        None => return Err(err("unterminated string")),
                        Some(&q) if q == c => break,
                        Some(b'@') if b.get(j + 1) == Some(&b'(') => {
                            j = find_close_paren(b, j + 1).ok_or_else(|| err("unbalanced parentheses"))? + 1;
                        }
                        Some(_) => j += 1,
                    }
                }
                toks.push(Tok::Str(cond[i + 1..j].to_string()));
                i = j + 1;
            }
            b'$' | b'@' | b'%' if b.get(i + 1) == Some(&b'(') => {
                let close = find_close_paren(b, i + 1).ok_or_else(|| err("unbalanced parentheses"))?;
                toks.push(Tok::Expr(cond[i..=close].to_string()));
                i = close + 1;
            }
            _ if c.is_ascii_digit() || c == b'-' || c == b'+' || c == b'.' => {
                let start = i;
                i += 1;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.') {
                    i += 1;
                }
                toks.push(Tok::Expr(cond[start..i].to_string()));
            }
            _ if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'.' || b[i] == b'-') {
                    i += 1;
                }
                let word = &cond[start..i];
                let mut j = i;
                while j < b.len() && b[j] == b' ' {
                    j += 1;
                }
                if word.eq_ignore_ascii_case("and") {
                    toks.push(Tok::And);
                } else if word.eq_ignore_ascii_case("or") {
                    toks.push(Tok::Or);
                } else if j < b.len() && b[j] == b'(' {
                    toks.push(Tok::Func(word.to_string()));
                } else {
                    toks.push(Tok::Expr(word.to_string()));
                }
            }
            _ => return Err(err(&format!("unexpected character '{}'", c as char))),
        }
    }
    Ok(toks)
}

struct Parser<'t> {
    toks: &'t [Tok],
    pos: usize,
    cond: &'t str,
}

impl<'t> Parser<'t> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn err(&self, msg: &str) -> EvalError {
        EvalError::invalid(format!("Invalid condition \"{}\": {msg}", self.cond))
    }

    fn expr(&mut self) -> Result<Node> {
        let mut left = self.and()?;
        while self.peek() == Some(&Tok::Or) {
            self.pos += 1;
            let right = self.and()?;
            left = Node::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Node> {
        let mut left = self.unary()?;
        while self.peek() == Some(&Tok::And) {
            self.pos += 1;
            let right = self.unary()?;
            left = Node::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Node> {
        if self.peek() == Some(&Tok::Not) {
            self.pos += 1;
            return Ok(Node::Not(Box::new(self.unary()?)));
        }
        self.cmp()
    }

    fn cmp(&mut self) -> Result<Node> {
        let left = self.factor()?;
        if let Some(Tok::Op(op)) = self.peek() {
            let op = *op;
            self.pos += 1;
            let right = self.factor()?;
            return Ok(Node::Cmp(op, Box::new(left), Box::new(right)));
        }
        Ok(left)
    }

    fn factor(&mut self) -> Result<Node> {
        let tok = self.peek().cloned().ok_or_else(|| self.err("unexpected end"))?;
        self.pos += 1;
        match tok {
            Tok::LParen => {
                let e = self.expr()?;
                if self.peek() != Some(&Tok::RParen) {
                    return Err(self.err("expected ')'"));
                }
                self.pos += 1;
                Ok(e)
            }
            Tok::Func(name) => {
                if self.peek() != Some(&Tok::LParen) {
                    return Err(self.err("expected '('"));
                }
                self.pos += 1;
                let mut args = Vec::new();
                if self.peek() != Some(&Tok::RParen) {
                    loop {
                        args.push(self.factor()?);
                        match self.peek() {
                            Some(Tok::Comma) => self.pos += 1,
                            Some(Tok::RParen) => break,
                            _ => return Err(self.err("expected ',' or ')'")),
                        }
                    }
                }
                self.pos += 1;
                Ok(Node::Func(name, args))
            }
            Tok::Str(s) | Tok::Expr(s) => Ok(Node::Leaf(s)),
            _ => Err(self.err("unexpected token")),
        }
    }
}

/// Parsed condition trees by condition text, shared by all evaluations of a graph construction.
pub type ConditionCache = std::sync::RwLock<std::collections::HashMap<String, std::sync::Arc<Parsed>>>;

#[derive(Debug)]
pub struct Parsed(Node);

fn cache_disabled() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| std::env::var("MSBUILD_GRAPH_NO_CONDITION_CACHE").is_ok_and(|v| v == "1"))
}

fn parse(cond: &str) -> Result<Node> {
    let toks = tokenize(cond)?;
    let mut p = Parser { toks: &toks, pos: 0, cond };
    let node = p.expr()?;
    if p.pos != toks.len() {
        return Err(p.err("unexpected trailing tokens"));
    }
    Ok(node)
}

/// `ConversionUtilities.TryConvertDecimalOrHexToDouble`.
fn to_number(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.len() > 2 && (t.starts_with("0x") || t.starts_with("0X")) {
        return i64::from_str_radix(&t[2..], 16).ok().map(|v| v as f64);
    }
    if t.is_empty() || !t.bytes().all(|c| c.is_ascii_digit() || c == b'.' || c == b'-' || c == b'+') {
        return None;
    }
    t.parse::<f64>().ok()
}

fn to_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "!false" | "!off" | "!no" => Some(true),
        "false" | "off" | "no" | "!true" | "!on" | "!yes" => Some(false),
        _ => None,
    }
}

fn to_version(s: &str) -> Option<Vec<i64>> {
    crate::functions::parse_system_version(s)
}

pub struct ConditionEvaluator<'a, 'e> {
    pub expander: &'a Expander<'e>,
    /// Directory used to resolve relative paths in Exists().
    pub directory: &'a str,
}

impl ConditionEvaluator<'_, '_> {
    pub fn evaluate(&self, cond: &str) -> Result<bool> {
        let trimmed = cond.trim();
        if trimmed.is_empty() {
            return Ok(true);
        }
        if cache_disabled() {
            return self.eval_bool(&parse(trimmed)?, cond);
        }
        let cached = self.expander.env.conditions.read().unwrap().get(trimmed).cloned();
        let node = match cached {
            Some(n) => n,
            None => {
                let n = std::sync::Arc::new(Parsed(parse(trimmed)?));
                self.expander.env.conditions.write().unwrap().insert(trimmed.to_string(), n.clone());
                n
            }
        };
        self.eval_bool(&node.0, cond)
    }

    fn expand(&self, s: &str) -> Result<String> {
        Ok(unescape(&self.expander.expand_all(s)?).into_owned())
    }

    fn eval_bool(&self, n: &Node, cond: &str) -> Result<bool> {
        Ok(match n {
            Node::Or(a, b) => self.eval_bool(a, cond)? || self.eval_bool(b, cond)?,
            Node::And(a, b) => self.eval_bool(a, cond)? && self.eval_bool(b, cond)?,
            Node::Not(a) => !self.eval_bool(a, cond)?,
            Node::Cmp(op, a, b) => {
                let l = self.eval_str(a)?;
                let r = self.eval_str(b)?;
                compare(*op, &l, &r, cond)?
            }
            Node::Func(name, args) => self.eval_func(name, args, cond)?,
            Node::Leaf(s) => {
                let v = self.expand(s)?;
                to_bool(&v).ok_or_else(|| {
                    EvalError::invalid(format!("Specified condition \"{cond}\" evaluates to \"{v}\" instead of a boolean."))
                })?
            }
        })
    }

    fn eval_str(&self, n: &Node) -> Result<String> {
        match n {
            Node::Leaf(s) => self.expand(s),
            // A boolean sub-expression used as an operand (rare).
            other => Ok(if self.eval_bool(other, "")? { "true".into() } else { "false".into() }),
        }
    }

    fn eval_func(&self, name: &str, args: &[Node], cond: &str) -> Result<bool> {
        let arg = |i: usize| -> Result<String> {
            args.get(i).map(|a| self.eval_str(a)).unwrap_or_else(|| Err(EvalError::invalid(format!("Missing argument in \"{cond}\""))))
        };
        match name.to_ascii_lowercase().as_str() {
            "exists" => {
                // Like MSBuild: the argument expands to a ';'-separated file list; true only if it's non-empty and every
                // file or directory exists.
                let escaped = match args.first() {
                    Some(Node::Leaf(s)) => self.expander.expand_all(s)?.into_owned(),
                    Some(other) => self.eval_str(other)?,
                    None => return Err(EvalError::invalid(format!("Missing argument in \"{cond}\""))),
                };
                let mut any = false;
                for p in escaped.split(';').map(str::trim).filter(|p| !p.is_empty()) {
                    any = true;
                    let full = paths::full_path(self.directory, &paths::fix_separators(&unescape(p)));
                    if !(paths::file_exists(&full) || paths::dir_exists(&full)) {
                        return Ok(false);
                    }
                }
                Ok(any)
            }
            "hastrailingslash" => Ok(arg(0)?.ends_with(['/', '\\'])),
            _ => Err(EvalError::invalid(format!("Unknown condition function \"{name}\" in \"{cond}\""))),
        }
    }
}

fn compare(op: RelOp, l: &str, r: &str, cond: &str) -> Result<bool> {
    let (ln, rn) = (to_number(l), to_number(r));
    match op {
        RelOp::Eq | RelOp::Ne => {
            let eq = if let (Some(a), Some(b)) = (ln, rn) {
                a == b
            } else if let (Some(a), Some(b)) = (to_bool(l), to_bool(r)) {
                a == b
            } else {
                crate::ci::eq_ignore_case(l, r)
            };
            Ok(if op == RelOp::Eq { eq } else { !eq })
        }
        _ => {
            let ord = if let (Some(a), Some(b)) = (ln, rn) {
                a.partial_cmp(&b).unwrap_or(Ordering::Equal)
            } else if let (Some(a), Some(b)) = (to_version(l), to_version(r)) {
                a.cmp(&b)
            } else {
                return Err(EvalError::invalid(format!(
                    "A numeric comparison was attempted on \"{l}\" / \"{r}\" that do not evaluate to numbers in condition \"{cond}\"."
                )));
            };
            Ok(match op {
                RelOp::Lt => ord == Ordering::Less,
                RelOp::Gt => ord == Ordering::Greater,
                RelOp::Le => ord != Ordering::Greater,
                RelOp::Ge => ord != Ordering::Less,
                _ => unreachable!(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expander::{FileCtx, PropLookup};
    use crate::functions::FnEnv;
    use std::collections::HashMap;

    struct P(HashMap<String, String>);
    impl PropLookup for P {
        fn get_prop(&self, name: &str) -> Option<&str> {
            self.0.get(&name.to_ascii_lowercase()).map(|s| s.as_str())
        }
    }

    fn eval(cond: &str) -> bool {
        let mut m = HashMap::new();
        m.insert("a".to_string(), "Debug".to_string());
        m.insert("n".to_string(), "10".to_string());
        m.insert("t".to_string(), "true".to_string());
        let p = P(m);
        let f = FileCtx::new("c:\\x\\p.proj");
        let env = FnEnv::default();
        let e = Expander { props: &p, file: &f, project_dir: "c:\\x", items: None, item: None, env: &env };
        ConditionEvaluator { expander: &e, directory: "c:\\x" }.evaluate(cond).unwrap()
    }

    #[test]
    fn conditions() {
        assert!(eval("'$(A)' == 'debug'"));
        assert!(eval("'$(A)' != 'Release' and ('$(N)' > '9' or false)"));
        assert!(eval("$(T)"));
        assert!(!eval("!$(T)"));
        assert!(eval("'$(N)' == '10.0'"));
        assert!(eval("'$(Undefined)' == ''"));
        assert!(eval("'1.2.3' < '1.10.0'"));
        assert!(eval("HasTrailingSlash('a\\')"));
        assert!(eval("'$([MSBuild]::Add($(N), 5))' == '15'"));
        assert!(eval("$([System.String]::IsNullOrEmpty('$(Undefined)'))"));
        assert!(eval("'$(A.ToLower())' == 'debug' And '$(A.Length)' == '5'"));
    }
}
