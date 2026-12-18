use std::iter::Peekable;

use crate::engine::Command;
use logos::{Logos, Span};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error<'s> {
    Unexpected(Span, &'s str),
    Unmatched(Token),
}

pub struct Parser<'s> {
    lexer: logos::Lexer<'s, Token>,
    peeked: Option<(Span, Token)>,
}

pub const TAB_WIDTH: usize = 2;

pub type CST<'s> = Vec<Element<'s>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Element<'s> {
    Word(&'s str),   // `exit` `my_func` etc.
    Symbol(&'s str), // `*` `!` etc.
    Number(&'s str, i64),
    Whitespace(usize),
    Claused([char; 2], CST<'s>),
    Error { error: Error<'s>, excess: &'s str },
}

impl<'s> Parser<'s> {
    pub fn new(text: &'s str) -> Self {
        Self {
            lexer: logos::Lexer::new(text),
            peeked: None,
        }
    }

    pub fn run(mut self) -> CST<'s> {
        let cst = CST::new();
        self.element(cst)
    }

    // Get the next token while implicitly handling whitespace and eof/error -to-token conversion
    fn next(&mut self, cst: &mut CST<'s>) -> Token {
        match self.peeked {
            Some((_, token)) => {
                self.peeked = None;
                token
            }
            None => self.eat_next(cst),
        }
    }

    fn eat_next(&mut self, cst: &mut CST<'s>) -> Token {
        loop {
            let Some(token) = self.lexer.next() else {
                break Token::EOF;
            };
            match token {
                Ok(Token::Tab) => match cst.last_mut() {
                    Some(Element::Whitespace(width)) => *width += TAB_WIDTH,
                    _ => cst.push(Element::Whitespace(TAB_WIDTH)),
                },
                Ok(Token::Whitespace) => {
                    let span = self.lexer.span();
                    let len = span.len();
                    match cst.last_mut() {
                        Some(Element::Whitespace(width)) => *width += len,
                        _ => cst.push(Element::Whitespace(len)),
                    }
                }
                Ok(token) => break token,
                Err(()) => break Token::Error,
            }
        }
    }

    fn peek(&mut self, cst: &mut CST<'s>) -> Token {
        match self.peeked {
            Some((_, token)) => token,
            None => {
                let token = self.eat_next(cst);
                let span = self.lexer.span();
                self.peeked = Some((span, token));
                token
            }
        }
    }

    fn span(&self) -> Span {
        self.peeked
            .clone()
            .map(|(span, _)| span)
            .unwrap_or_else(|| self.lexer.span())
    }

    fn element(&mut self, mut cst: CST<'s>) -> CST<'s> {
        loop {
            match self.peek(&mut cst) {
                Token::Symbol => {
                    self.peeked.take();
                    let slice = self.lexer.slice();
                    cst.push(Element::Symbol(slice));
                }
                Token::Number => {
                    let raw = self.lexer.slice();
                    let n = raw.parse().unwrap();
                    cst.push(Element::Number(raw, n))
                }
                Token::Word => {
                    self.peeked.take();
                    let slice = self.lexer.slice();
                    cst.push(Element::Word(slice));
                }
                Token::ParenOpen => {
                    self.peeked.take();
                    let remainder = self.lexer.remainder();
                    match self.clause(Token::ParenClose) {
                        Err(error) => self.error(Some(remainder), error, &mut cst),
                        Ok(inner) => cst.push(Element::Claused(['(', ')'], inner)),
                    }
                    // let inner = self.clause(Token::ParenClose);
                    // cst.push(Element::Claused(['(', ')'], inner));
                }
                Token::CurlyOpen => {
                    self.peeked.take();
                    let remainder = self.lexer.remainder();
                    match self.clause(Token::CurlyClose) {
                        Err(error) => self.error(Some(remainder), error, &mut cst),
                        Ok(inner) => cst.push(Element::Claused(['{', '}'], inner)),
                    }
                    // let inner = self.clause(Token::CurlyClose);
                    // cst.push(Element::Claused(['{', '}'], inner));
                }
                Token::Error => {
                    let span = self.span();
                    self.peeked.take();
                    let text = &self.lexer.source()[span.clone()];
                    self.error(None, Error::Unexpected(span, text), &mut cst);
                    break;
                }
                Token::Newline => {
                    self.peeked.take();
                }
                Token::CurlyClose | Token::ParenClose | Token::EOF => break,
                Token::Whitespace | Token::Tab => unreachable!(),
            }
        }

        cst
    }

    fn clause(&mut self, end: Token) -> Result<CST<'s>, Error<'s>> {
        let cst = CST::new();
        let mut cst = self.element(cst);

        let token = self.next(&mut cst);

        if token == Token::EOF {
            return Err(Error::Unmatched(end));
            // self.error(Error::Unmatched(end), &mut cst);
        } else if token != end {
            let span = self.span();
            let text = &self.lexer.source()[span.clone()];
            return Err(Error::Unexpected(span, text));
            // self.error(Error::Unexpected(span, text), &mut cst);
        }

        Ok(cst)
    }

    fn error(&self, excess: Option<&'s str>, error: Error<'s>, cst: &mut CST<'s>) {
        cst.push(Element::Error {
            error,
            excess: excess.unwrap_or_else(|| &self.lexer.remainder().get(1..).unwrap_or("")),
        });
    }
}

#[derive(Logos, Debug, PartialEq, Eq, Clone, Copy)]
#[logos(skip r"[\r]+")]
pub enum Token {
    #[regex("[a-zA-Z_]+")]
    Word,

    #[regex(r#"[:\\!+/*&%@$?^~<>=|-]"#)]
    Symbol,

    #[token("{")]
    CurlyOpen,
    #[token("}")]
    CurlyClose,

    #[token("(")]
    ParenOpen,
    #[token(")")]
    ParenClose,

    #[token("\n")]
    Newline,

    #[regex(r"-?(0x[0-9A-Fa-f]+|0b[01]+|\d+)")]
    Number,

    #[regex(" +")]
    Whitespace,
    #[token("\t")]
    Tab,

    Error,
    EOF,
}

#[cfg(test)]
mod tests {
    use super::*;
    use Element::*;

    #[track_caller]
    fn cmp<'s>(line: &'s str, expected: impl Into<CST<'s>>) {
        let cst = Parser::new(line).run();
        assert_eq!(cst, expected.into());
    }

    fn w(n: usize) -> Element<'static> {
        Element::Whitespace(n)
    }

    #[test]
    fn single_keyword() {
        cmp("exit", [Word("exit")]);
        cmp("  \t    exit ", [w(8), Word("exit"), w(1)]);
    }

    #[test]
    fn query() {
        cmp(
            "{ load_* }",
            [Claused(
                ['{', '}'],
                vec![w(1), Word("load_"), Symbol("*"), w(1)],
            )],
        );
    }
}
