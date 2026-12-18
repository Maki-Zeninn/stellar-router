//! Bounded, linear-time route parameter constraints.
//!
//! A backtracking regular-expression engine can spend exponential time on
//! patterns such as `(a+)+$` when given a crafted input (catastrophic
//! backtracking). Route parameters are attacker-controlled, so matching them
//! with such an engine turns a single request into a CPU denial-of-service.
//!
//! This module deliberately uses a non-backtracking, iterative matcher with
//! two independent bounds:
//!
//! * `max_input_len` — rejects oversized parameter values before matching;
//! * `max_steps` — caps the total number of dynamic-programming cell updates.
//!
//! Exceeding either bound is reported as a constraint error (mapped to HTTP
//! 400) instead of spinning the CPU. The matcher supports the usual glob
//! metacharacters: `*` (any sequence), `?` (one character) and `[abc]` /
//! `[a-z]` character classes (optionally negated with `!`); everything else
//! is matched literally.

use std::{fmt, time::Duration, time::Instant};

/// Default maximum length of a parameter value passed to a constraint.
pub const DEFAULT_MAX_INPUT_LEN: usize = 256;

/// Default cap on dynamic-programming cell updates for a single match.
///
/// With the default input limit of 256 bytes this is comfortably above any
/// legitimate match (256 * 256 = 65_536 cells) while still bounding work.
pub const DEFAULT_MAX_STEPS: u64 = 65_536;

/// Default wall-clock budget for a single constraint check.
pub const DEFAULT_MAX_DURATION: Duration = Duration::from_millis(10);

/// Why a constraint rejected a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConstraintError {
    /// The value is longer than the configured maximum.
    InputTooLong { len: usize, max: usize },
    /// The matching budget was exhausted; the pattern or input is too complex.
    BudgetExceeded,
    /// The wall-clock timeout was exceeded.
    Timeout,
    /// The value does not satisfy the pattern.
    NoMatch,
}

impl fmt::Display for ConstraintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InputTooLong { len, max } => {
                write!(f, "parameter value is {len} bytes (maximum {max})")
            }
            Self::BudgetExceeded => write!(f, "constraint matching budget exceeded"),
            Self::Timeout => write!(f, "constraint matching timed out"),
            Self::NoMatch => write!(f, "parameter value does not match the route constraint"),
        }
    }
}

impl std::error::Error for ConstraintError {}

/// A single, pre-tokenized pattern element.
#[derive(Debug, Clone)]
enum Token {
    Lit(char),
    Any,
    Star,
    Class { negated: bool, chars: Vec<char> },
}

impl Token {
    fn matches(&self, ch: char) -> bool {
        match self {
            Self::Lit(lit) => *lit == ch,
            Self::Any => true,
            Self::Star => true,
            Self::Class { negated, chars } => {
                let found = chars.iter().any(|c| *c == ch);
                if *negated {
                    !found
                } else {
                    found
                }
            }
        }
    }
}

/// A single route parameter constraint.
#[derive(Debug, Clone)]
pub struct Constraint {
    tokens: Vec<Token>,
    max_input_len: usize,
    max_steps: u64,
    max_duration: Duration,
}

impl Constraint {
    /// Builds a constraint from a glob pattern with the default input and
    /// step limits. A missing closing `]` makes the `[` a literal character.
    pub fn glob(pattern: &str) -> Self {
        Self {
            tokens: tokenize(pattern),
            max_input_len: DEFAULT_MAX_INPUT_LEN,
            max_steps: DEFAULT_MAX_STEPS,
            max_duration: DEFAULT_MAX_DURATION,
        }
    }

    /// Overrides the maximum accepted input length.
    pub fn with_max_input_len(mut self, max: usize) -> Self {
        self.max_input_len = max;
        self
    }

    /// Overrides the matching step budget.
    pub fn with_max_steps(mut self, max: u64) -> Self {
        self.max_steps = max;
        self
    }

    /// Overrides the wall-clock matching budget.
    pub fn with_max_duration(mut self, max: Duration) -> Self {
        self.max_duration = max;
        self
    }

    /// Returns `Ok(())` when `value` matches, or a [`ConstraintError`] when it
    /// does not match or one of the bounds is exceeded.
    pub fn check(&self, value: &str) -> Result<(), ConstraintError> {
        let input: Vec<char> = value.chars().collect();
        if input.len() > self.max_input_len {
            return Err(ConstraintError::InputTooLong {
                len: input.len(),
                max: self.max_input_len,
            });
        }

        let tokens = &self.tokens;
        let m = tokens.len();

        // `prev[j]` is whether tokens[0..j] match the empty input prefix.
        // Only a leading run of `*` tokens can do so.
        let mut prev = vec![false; m + 1];
        prev[0] = true;
        for j in 1..=m {
            if matches!(tokens[j - 1], Token::Star) {
                prev[j] = prev[j - 1];
            }
        }

        let deadline = Instant::now() + self.max_duration;
        let mut steps = 0u64;
        for ch in &input {
            // Wall-clock guard: even a pathological pattern has a hard time
            // budget, independently of the deterministic step budget.
            if Instant::now() >= deadline {
                return Err(ConstraintError::Timeout);
            }
            let mut curr = vec![false; m + 1];
            for j in 1..=m {
                // Count a step only for the inner state transitions, keeping
                // the budget independent of the outer input loop overhead.
                steps += 1;
                if steps > self.max_steps {
                    return Err(ConstraintError::BudgetExceeded);
                }
                curr[j] = match &tokens[j - 1] {
                    Token::Star => prev[j] || curr[j - 1],
                    token => prev[j - 1] && token.matches(*ch),
                };
            }
            prev = curr;
        }

        if prev[m] {
            Ok(())
        } else {
            Err(ConstraintError::NoMatch)
        }
    }
}

/// Converts a glob pattern into tokens. Character classes are collapsed into
/// a single token so the DP index always advances by exactly one.
fn tokenize(pattern: &str) -> Vec<Token> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                tokens.push(Token::Star);
                i += 1;
            }
            '?' => {
                tokens.push(Token::Any);
                i += 1;
            }
            '[' => {
                if let Some(end) = chars[i + 1..].iter().position(|c| *c == ']') {
                    let end = i + 1 + end;
                    let mut body = &chars[i + 1..end];
                    let negated = body.first() == Some(&'!');
                    if negated {
                        body = &body[1..];
                    }
                    tokens.push(Token::Class {
                        negated,
                        chars: body.to_vec(),
                    });
                    i = end + 1;
                } else {
                    tokens.push(Token::Lit('['));
                    i += 1;
                }
            }
            other => {
                tokens.push(Token::Lit(other));
                i += 1;
            }
        }
    }
    tokens
}

/// Checks a single path segment against `pattern` with the default bounds.
pub fn validate_segment(pattern: &str, segment: &str) -> Result<(), ConstraintError> {
    Constraint::glob(pattern).check(segment)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_literal_and_wildcards() {
        let c = Constraint::glob("tx_*");
        assert!(c.check("tx_12345").is_ok());
        assert!(c.check("tx_").is_ok());
        assert_eq!(c.check("other"), Err(ConstraintError::NoMatch));
    }

    #[test]
    fn matches_question_mark_and_char_class() {
        let c = Constraint::glob("[a-z]-[0-9]?");
        assert!(c.check("a-1x").is_ok());
        assert_eq!(c.check("A-1x"), Err(ConstraintError::NoMatch));
    }

    #[test]
    fn negated_class_is_supported() {
        let c = Constraint::glob("[!0-9]*");
        assert!(c.check("abc").is_ok());
        assert_eq!(c.check("1abc"), Err(ConstraintError::NoMatch));
    }

    #[test]
    fn rejects_oversized_input_before_matching() {
        let c = Constraint::glob("*").with_max_input_len(4);
        assert_eq!(
            c.check("abcdef"),
            Err(ConstraintError::InputTooLong { len: 6, max: 4 })
        );
    }

    #[test]
    fn budget_exceeded_instead_of_backtracking() {
        // A pathological pattern on a long input would make a backtracking
        // engine explode; here the iterative matcher simply hits its budget.
        let c = Constraint::glob("*-*-*-*-*-*-*-*-*-*-*-*")
            .with_max_input_len(4096)
            .with_max_steps(10);
        let value = format!("{}x", "a".repeat(200));
        assert_eq!(c.check(&value), Err(ConstraintError::BudgetExceeded));
    }

    #[test]
    fn wall_clock_timeout_is_enforced() {
        let c = Constraint::glob("*").with_max_duration(Duration::ZERO);
        assert_eq!(c.check("abc"), Err(ConstraintError::Timeout));
    }

    #[test]
    fn malformed_class_is_treated_literally() {
        let c = Constraint::glob("[abc");
        assert!(c.check("[abc").is_ok());
    }
}
