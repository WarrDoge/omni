//! Boolean expression parser and evaluator for `-k` (keyword) and `-m` (marker) filters.

use thiserror::Error;

const MAX_DEPTH: usize = 64;

/// Errors produced while parsing a filter expression.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FilterError {
    #[error("Filter expression cannot be empty")]
    Empty,
    #[error("Unexpected token `{0}` in filter expression")]
    UnexpectedToken(String),
    #[error("Unclosed parenthesis in filter expression")]
    UnclosedParen,
    #[error("Expected an identifier or `(` in filter expression")]
    ExpectedOperand,
    #[error("Filter expression exceeds maximum nesting depth ({MAX_DEPTH})")]
    TooDeep,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    And,
    Or,
    Not,
    LParen,
    RParen,
    Ident(String),
}

/// Parsed boolean filter expression tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterExpr {
    Atom(String),
    Not(Box<Self>),
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
}

impl FilterExpr {
    /// Parses a pytest-style boolean expression supporting `and`, `or`, `not`, and parentheses.
    pub fn parse(input: &str) -> Result<Self, FilterError> {
        let tokens = tokenize(input);
        if tokens.is_empty() {
            return Err(FilterError::Empty);
        }
        let mut parser = Parser {
            tokens: &tokens,
            position: 0,
            depth: 0,
        };
        let expr = parser.parse_or()?;
        if let Some(token) = parser.peek() {
            return Err(FilterError::UnexpectedToken(format!("{token:?}")));
        }
        Ok(expr)
    }

    /// Evaluates the expression using `predicate` to test each atom.
    pub fn evaluate<F>(&self, predicate: &F) -> bool
    where
        F: Fn(&str) -> bool,
    {
        match self {
            Self::Atom(name) => predicate(name),
            Self::Not(inner) => !inner.evaluate(predicate),
            Self::And(left, right) => left.evaluate(predicate) && right.evaluate(predicate),
            Self::Or(left, right) => left.evaluate(predicate) || right.evaluate(predicate),
        }
    }
}

fn tokenize(input: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();

    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == '(' {
            chars.next();
            tokens.push(Token::LParen);
            continue;
        }
        if ch == ')' {
            chars.next();
            tokens.push(Token::RParen);
            continue;
        }

        let mut word = String::new();
        while let Some(&next) = chars.peek() {
            if next.is_whitespace() || next == '(' || next == ')' {
                break;
            }
            word.push(next);
            chars.next();
        }

        match word.as_str() {
            "and" => tokens.push(Token::And),
            "or" => tokens.push(Token::Or),
            "not" => tokens.push(Token::Not),
            _ => tokens.push(Token::Ident(word)),
        }
    }

    tokens
}

struct Parser<'a> {
    tokens: &'a [Token],
    position: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.position)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let token = self.tokens.get(self.position)?;
        self.position += 1;
        Some(token)
    }

    fn enter_depth(&mut self) -> Result<(), FilterError> {
        if self.depth >= MAX_DEPTH {
            return Err(FilterError::TooDeep);
        }
        self.depth += 1;
        Ok(())
    }

    fn parse_or(&mut self) -> Result<FilterExpr, FilterError> {
        let mut left = self.parse_and()?;
        while matches!(self.peek(), Some(Token::Or)) {
            self.next();
            let right = self.parse_and()?;
            left = FilterExpr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<FilterExpr, FilterError> {
        let mut left = self.parse_not()?;
        while matches!(self.peek(), Some(Token::And)) {
            self.next();
            let right = self.parse_not()?;
            left = FilterExpr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<FilterExpr, FilterError> {
        if matches!(self.peek(), Some(Token::Not)) {
            self.next();
            self.enter_depth()?;
            let inner = self.parse_not();
            self.depth -= 1;
            return Ok(FilterExpr::Not(Box::new(inner?)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<FilterExpr, FilterError> {
        match self.next() {
            Some(Token::Ident(name)) => Ok(FilterExpr::Atom(name.clone())),
            Some(Token::LParen) => {
                self.enter_depth()?;
                let expr = self.parse_or();
                self.depth -= 1;
                let expr = expr?;
                if !matches!(self.next(), Some(Token::RParen)) {
                    return Err(FilterError::UnclosedParen);
                }
                Ok(expr)
            }
            Some(token) => Err(FilterError::UnexpectedToken(format!("{token:?}"))),
            None => Err(FilterError::ExpectedOperand),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_precedence_and_grouping() {
        let expr = FilterExpr::parse("slow or fast and not flaky").expect("parse");
        let eval = |tags: &[&str]| expr.evaluate(&|atom| tags.contains(&atom));

        assert!(eval(&["slow"]));
        assert!(eval(&["fast"]));
        assert!(!eval(&["fast", "flaky"]));
        assert!(eval(&["slow", "flaky"]));

        let grouped = FilterExpr::parse("(slow or fast) and not flaky").expect("parse");
        assert!(!grouped.evaluate(&|atom| ["slow", "flaky"].contains(&atom)));
    }

    #[test]
    fn rejects_invalid_and_deeply_nested_expressions() {
        assert_eq!(FilterExpr::parse("   "), Err(FilterError::Empty));
        assert_eq!(FilterExpr::parse("(slow"), Err(FilterError::UnclosedParen));
        assert_eq!(
            FilterExpr::parse("and slow"),
            Err(FilterError::UnexpectedToken("And".into()))
        );
        let deep = format!("{}a{}", "(".repeat(70), ")".repeat(70));
        assert_eq!(FilterExpr::parse(&deep), Err(FilterError::TooDeep));
    }
}
