//! Pratt parser for the Bases expression language.
//!
//! Precedence follows JavaScript, which is what the Bases docs instruct:
//! `* / %` > `+ -` > relational > equality > `&&` > `||` > unary.
//!
//! Two deliberate divergences from Obsidian's own parser, both because its help
//! site documents the behaviour and its runtime rejects it (obsidian-help
//! #1095):
//!   - member access on a bare numeric literal: `(1).isTruthy()` works, and we
//!     also accept the documented `1.isTruthy()` spelling;
//!   - `and` / `or` are accepted as aliases for `&&` / `||`, since real vaults
//!     use both spellings. `not` is NOT: it is a reserved word with no working
//!     position, here and in Obsidian, and `!` is the only negation.

use crate::ast::{BinOp, Literal, Node, NodeKind, Precedence, Span, UnaryOp};
use crate::depth::{Depth, EXPRESSION, MAX_DEPTH, too_deep};
use crate::error::{BasesError, Result};
use crate::lexer::{Tok, Token, lex};

pub fn parse(input: &str) -> Result<Node> {
    // An empty expression is null in Obsidian, not a syntax error: an empty
    // formula is a blank column and an empty filter matches nothing.
    if input.trim().is_empty() {
        return Ok(Node::new(
            NodeKind::Literal(Literal::Null),
            Span {
                start: 0,
                end: input.len(),
            },
        ));
    }
    let mut parser = Parser {
        tokens: lex(input)?,
        pos: 0,
        source_len: input.len(),
        height: 0,
    };
    let node = parser.parse_expression(Precedence::Lowest, &Depth::new())?;
    parser.finish()?;
    Ok(node)
}

/// Parse without throwing. Used by the filter-inversion pass, which probes
/// whether an expression is shaped like something it can invert.
pub fn try_parse(input: &str) -> Option<Node> {
    parse(input).ok()
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    source_len: usize,
    /// The height of the tree most recently returned by a `parse_*` method.
    ///
    /// `Depth` counts frames, and a chain (`a.b.c`, `a + b + c`) is built by a
    /// loop: it nests the tree one level per link without nesting a frame. The
    /// tree is what the evaluator walks and what `Drop` recurses through, so
    /// its height is held to the same limit.
    height: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        // The token list always ends in Eof, so this cannot run off the end.
        self.tokens
            .get(self.pos)
            .unwrap_or_else(|| self.tokens.last().expect("non-empty"))
    }

    fn next(&mut self) -> Result<Token> {
        let tok = self.tokens.get(self.pos).cloned().ok_or_else(|| {
            BasesError::new("Unexpected end of expression").with_position(self.source_len)
        })?;
        self.pos += 1;
        Ok(tok)
    }

    fn at(&self, kind: Tok) -> bool {
        self.peek().kind == kind
    }

    fn advance(&mut self) {
        self.pos += 1;
    }

    fn finish(&self) -> Result<()> {
        if !self.at(Tok::Eof) {
            let tok = self.peek();
            return Err(BasesError::new(format!(
                "Unexpected token \"{}\" after expression",
                tok.raw
            ))
            .with_position(tok.start));
        }
        Ok(())
    }

    /// Parse one expression at `precedence`, spending a nesting level.
    ///
    /// The spend is here rather than in `parse_prefix` because this is the frame
    /// that recurses: every `(`, `!`, `-`, `[` and right-hand operand costs one
    /// more of these, and each `Result` in the frame is stack the guard does not
    /// get back. This is the walk that sets the crate's depth limit — see
    /// [`crate::depth`] for the measurement behind the number.
    fn parse_expression(&mut self, precedence: Precedence, depth: &Depth) -> Result<Node> {
        let _level = depth.enter(EXPRESSION)?;
        let mut left = self.parse_prefix(depth)?;
        while let Some(op) = self.peek_infix() {
            let prec = precedence_of(op);
            if prec < precedence {
                break;
            }
            let left_height = self.height;
            self.height = 0;
            left = self.parse_infix_rest(op, left, prec, depth)?;
            self.height = self.height.max(left_height) + 1;
            if self.height > MAX_DEPTH {
                return Err(too_deep(EXPRESSION));
            }
        }
        Ok(left)
    }

    /// Parse the operand of a prefix operator that has already been consumed.
    fn parse_unary(&mut self, op: UnaryOp, start: usize, depth: &Depth) -> Result<Node> {
        let operand = self.parse_expression(Precedence::Unary, depth)?;
        self.height += 1;
        let end = operand.span.end;
        Ok(Node::new(
            NodeKind::Unary {
                op,
                operand: Box::new(operand),
            },
            Span { start, end },
        ))
    }

    fn parse_prefix(&mut self, depth: &Depth) -> Result<Node> {
        let tok = self.peek().clone();
        let span = Span {
            start: tok.start,
            end: tok.end,
        };
        self.height = 1;
        match tok.kind {
            Tok::Number => {
                self.advance();
                Ok(Node::new(
                    NodeKind::Literal(Literal::Number(tok.number.unwrap_or_default())),
                    span,
                ))
            }
            Tok::Str => {
                self.advance();
                Ok(Node::new(
                    NodeKind::Literal(Literal::String(tok.text.clone().unwrap_or_default())),
                    span,
                ))
            }
            Tok::Regex => {
                self.advance();
                Ok(Node::new(
                    NodeKind::Literal(Literal::Regex(tok.regex.clone().unwrap_or_default())),
                    span,
                ))
            }
            Tok::True => {
                self.advance();
                Ok(Node::new(NodeKind::Literal(Literal::Bool(true)), span))
            }
            Tok::False => {
                self.advance();
                Ok(Node::new(NodeKind::Literal(Literal::Bool(false)), span))
            }
            Tok::Null => {
                self.advance();
                Ok(Node::new(NodeKind::Literal(Literal::Null), span))
            }
            Tok::Identifier => {
                self.advance();
                Ok(Node::new(
                    NodeKind::Identifier(tok.text.clone().unwrap_or_default()),
                    span,
                ))
            }
            Tok::LParen => {
                self.advance();
                let inner = self.parse_expression(Precedence::Lowest, depth)?;
                let close = self.next()?;
                if close.kind != Tok::RParen {
                    return Err(
                        BasesError::new("Expected closing parenthesis").with_position(close.start)
                    );
                }
                // The group's own span, so an error inside it still points at
                // the inner token rather than the open paren.
                Ok(Node::new(
                    inner.kind,
                    Span {
                        start: span.start,
                        end: close.end,
                    },
                ))
            }
            Tok::LBracket => {
                self.advance();
                self.parse_list(span.start, depth)
            }
            Tok::Bang => {
                self.advance();
                self.parse_unary(UnaryOp::Not, span.start, depth)
            }
            Tok::Minus => {
                self.advance();
                self.parse_unary(UnaryOp::Negate, span.start, depth)
            }
            _ => Err(BasesError::new(format!(
                "Unexpected token \"{}\"",
                if tok.raw.is_empty() {
                    "<end of input>"
                } else {
                    &tok.raw
                }
            ))
            .with_position(tok.start)),
        }
    }

    fn parse_list(&mut self, start: usize, depth: &Depth) -> Result<Node> {
        let mut elements = Vec::new();
        if self.at(Tok::RBracket) {
            let end = self.peek().end;
            self.advance();
            return Ok(Node::new(NodeKind::List(elements), Span { start, end }));
        }
        let mut tallest = 0;
        loop {
            elements.push(self.parse_expression(Precedence::Lowest, depth)?);
            tallest = tallest.max(self.height);
            if self.at(Tok::Comma) {
                self.advance();
                if self.at(Tok::RBracket) {
                    break;
                }
                continue;
            }
            break;
        }
        let close = self.next()?;
        if close.kind != Tok::RBracket {
            return Err(BasesError::new("Expected closing bracket").with_position(close.start));
        }
        self.height = tallest + 1;
        Ok(Node::new(
            NodeKind::List(elements),
            Span {
                start,
                end: close.end,
            },
        ))
    }

    /// The operator that would continue the expression here, if any.
    ///
    /// `not` is absent on purpose: `a not b` is a syntax error rather than an
    /// expression that silently forgets `a`.
    fn peek_infix(&self) -> Option<Infix> {
        let tok = self.peek();
        let op = match tok.kind {
            Tok::Plus => Infix::Binary(BinOp::Add),
            Tok::Minus => Infix::Binary(BinOp::Sub),
            Tok::Star => Infix::Binary(BinOp::Mul),
            Tok::Slash => Infix::Binary(BinOp::Div),
            Tok::Percent => Infix::Binary(BinOp::Rem),
            Tok::Eq => Infix::Binary(BinOp::Eq),
            Tok::NotEq => Infix::Binary(BinOp::NotEq),
            Tok::Gt => Infix::Binary(BinOp::Gt),
            Tok::GtEq => Infix::Binary(BinOp::GtEq),
            Tok::Lt => Infix::Binary(BinOp::Lt),
            Tok::LtEq => Infix::Binary(BinOp::LtEq),
            Tok::AndAnd => Infix::Binary(BinOp::And),
            Tok::OrOr => Infix::Binary(BinOp::Or),
            Tok::Keyword => match tok.raw.as_str() {
                "and" => Infix::Binary(BinOp::And),
                "or" => Infix::Binary(BinOp::Or),
                _ => return None,
            },
            Tok::LParen => Infix::Call,
            Tok::Dot => Infix::Member,
            Tok::LBracket => Infix::Index,
            _ => return None,
        };
        Some(op)
    }

    fn parse_infix_rest(
        &mut self,
        op: Infix,
        left: Node,
        prec: Precedence,
        depth: &Depth,
    ) -> Result<Node> {
        // The operator token itself is consumed. Its value is discarded, but the
        // advance is load-bearing: the caller's loop would otherwise never make
        // progress.
        self.advance();
        let left_span = left.span;

        match op {
            Infix::Call => {
                let mut args = Vec::new();
                let mut tallest = 0;
                if !self.at(Tok::RParen) {
                    loop {
                        args.push(self.parse_expression(Precedence::Lowest, depth)?);
                        tallest = tallest.max(self.height);
                        if self.at(Tok::Comma) {
                            self.advance();
                            if self.at(Tok::RParen) {
                                break;
                            }
                            continue;
                        }
                        break;
                    }
                }
                let close = self.next()?;
                if close.kind != Tok::RParen {
                    return Err(
                        BasesError::new("Expected closing parenthesis").with_position(close.start)
                    );
                }
                self.height = tallest;
                Ok(Node::new(
                    NodeKind::Call {
                        callee: Box::new(left),
                        args,
                    },
                    Span {
                        start: left_span.start,
                        end: close.end,
                    },
                ))
            }
            Infix::Member => {
                // Guard against `1 .toString()` reading as a float continuation.
                if self.at(Tok::Number) {
                    return Err(BasesError::new("Expected a property name after '.'")
                        .with_position(self.peek().start));
                }
                let name = self.next()?;
                if name.kind != Tok::Identifier && name.kind != Tok::Keyword {
                    return Err(BasesError::new("Expected a property name after '.'")
                        .with_position(name.start));
                }
                Ok(Node::new(
                    NodeKind::Member {
                        object: Box::new(left),
                        property: name.raw.clone(),
                    },
                    Span {
                        start: left_span.start,
                        end: name.end,
                    },
                ))
            }
            Infix::Index => {
                let index = self.parse_expression(Precedence::Lowest, depth)?;
                let close = self.next()?;
                if close.kind != Tok::RBracket {
                    return Err(
                        BasesError::new("Expected closing bracket").with_position(close.start)
                    );
                }
                Ok(Node::new(
                    NodeKind::Index {
                        object: Box::new(left),
                        index: Box::new(index),
                    },
                    Span {
                        start: left_span.start,
                        end: close.end,
                    },
                ))
            }
            Infix::Binary(bin) => {
                // One level tighter than the operator itself, so the caller's
                // loop picks up the next operator of the same precedence and
                // `10 - 3 - 2` is `(10 - 3) - 2`.
                let right = self.parse_expression(prec.tighter(), depth)?;
                let end = right.span.end;
                Ok(Node::new(
                    NodeKind::Binary {
                        op: bin,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    Span {
                        start: left_span.start,
                        end,
                    },
                ))
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Infix {
    Binary(BinOp),
    Call,
    Member,
    Index,
}

fn precedence_of(op: Infix) -> Precedence {
    match op {
        Infix::Binary(BinOp::Or) => Precedence::Or,
        Infix::Binary(BinOp::And) => Precedence::And,
        Infix::Binary(BinOp::Eq) | Infix::Binary(BinOp::NotEq) => Precedence::Equality,
        Infix::Binary(BinOp::Gt)
        | Infix::Binary(BinOp::GtEq)
        | Infix::Binary(BinOp::Lt)
        | Infix::Binary(BinOp::LtEq) => Precedence::Comparison,
        Infix::Binary(BinOp::Add) | Infix::Binary(BinOp::Sub) => Precedence::Term,
        Infix::Binary(BinOp::Mul) | Infix::Binary(BinOp::Div) | Infix::Binary(BinOp::Rem) => {
            Precedence::Factor
        }
        Infix::Call | Infix::Member | Infix::Index => Precedence::Call,
    }
}
