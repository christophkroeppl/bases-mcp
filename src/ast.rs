//! The expression AST.
//!
//! Spans are byte offsets, and every node carries them: a hard error has to
//! point at the token that caused it, and an error without a position is a
//! sentence the agent cannot act on.

use crate::lexer::RegexLiteral;
use crate::value::BasesValue;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Precedence {
    Lowest = 0,
    Or = 1,
    And = 2,
    Equality = 3,
    Comparison = 4,
    Term = 5,
    Factor = 6,
    Unary = 7,
    Call = 8,
    Member = 9,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Precedence {
    /// The next level up: what the right operand of a left-associative binary
    /// operator is parsed at.
    pub fn tighter(self) -> Self {
        match self {
            Precedence::Lowest => Precedence::Or,
            Precedence::Or => Precedence::And,
            Precedence::And => Precedence::Equality,
            Precedence::Equality => Precedence::Comparison,
            Precedence::Comparison => Precedence::Term,
            Precedence::Term => Precedence::Factor,
            Precedence::Factor => Precedence::Unary,
            Precedence::Unary => Precedence::Call,
            Precedence::Call | Precedence::Member => Precedence::Member,
        }
    }
}

/// A literal, with the value already resolved.
///
/// Literals are values rather than tokens because the evaluator must not have
/// to re-interpret a token to produce one, and because a `Literal` for a string
/// is the only place a raw source span stops being relevant.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Regex(RegexLiteral),
}

impl From<Literal> for BasesValue {
    fn from(l: Literal) -> Self {
        match l {
            Literal::Null => BasesValue::Null,
            Literal::Bool(b) => BasesValue::Bool(b),
            Literal::Number(n) => BasesValue::Number(n),
            Literal::String(s) => BasesValue::String(s),
            Literal::Regex(r) => BasesValue::Regex(r),
        }
    }
}

#[derive(Debug, Clone)]
pub enum NodeKind {
    Literal(Literal),
    Identifier(String),
    Unary {
        op: UnaryOp,
        operand: Box<Node>,
    },
    Binary {
        op: BinOp,
        left: Box<Node>,
        right: Box<Node>,
    },
    Call {
        callee: Box<Node>,
        args: Vec<Node>,
    },
    Member {
        object: Box<Node>,
        property: String,
    },
    Index {
        object: Box<Node>,
        index: Box<Node>,
    },
    List(Vec<Node>),
}

#[derive(Debug, Clone)]
pub struct Node {
    pub kind: NodeKind,
    pub span: Span,
}

impl Node {
    pub fn new(kind: NodeKind, span: Span) -> Self {
        Self { kind, span }
    }

    /// Collect the formulas this subtree reads, in source order.
    ///
    /// Only `formula.x` and `formula["x"]` count. A bare `x` is the NOTE
    /// property of that name — it normalises to `note.x` — so counting it would
    /// report a cycle for a formula that shares a name with a property it reads.
    pub fn formula_references<'a>(&'a self, out: &mut Vec<&'a str>) {
        let is_formula =
            |node: &Node| matches!(&node.kind, NodeKind::Identifier(n) if n == "formula");
        match &self.kind {
            NodeKind::Member { object, property } if is_formula(object) => out.push(property),
            NodeKind::Member { object, .. } => object.formula_references(out),
            NodeKind::Index { object, index } => {
                match &index.kind {
                    NodeKind::Literal(Literal::String(key)) if is_formula(object) => out.push(key),
                    _ => object.formula_references(out),
                }
                index.formula_references(out);
            }
            NodeKind::Unary { operand, .. } => operand.formula_references(out),
            NodeKind::Binary { left, right, .. } => {
                left.formula_references(out);
                right.formula_references(out);
            }
            // The callee too: `formula.x.contains("a")` reads `x` there.
            NodeKind::Call { callee, args } => {
                callee.formula_references(out);
                args.iter().for_each(|arg| arg.formula_references(out));
            }
            NodeKind::List(items) => items.iter().for_each(|item| item.formula_references(out)),
            NodeKind::Literal(_) | NodeKind::Identifier(_) => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Not,
    Negate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    NotEq,
    Gt,
    GtEq,
    Lt,
    LtEq,
    And,
    Or,
}

impl BinOp {
    /// The spelling used in error messages and by the filter-inversion pass.
    pub fn as_str(&self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Rem => "%",
            BinOp::Eq => "==",
            BinOp::NotEq => "!=",
            BinOp::Gt => ">",
            BinOp::GtEq => ">=",
            BinOp::Lt => "<",
            BinOp::LtEq => "<=",
            BinOp::And => "&&",
            BinOp::Or => "||",
        }
    }
}
