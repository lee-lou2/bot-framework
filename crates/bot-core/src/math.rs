//! Pure deterministic scaled-decimal arithmetic evaluator for the built-in `math.eval` tool.

const SCALE: i128 = 1_000_000;
const MAX_EXPR_BYTES: usize = 256;
const MAX_TOKENS: usize = 128;
const MAX_DEPTH: usize = 32;

/// Rounding policy applied to the final evaluated value.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RoundMode {
    #[default]
    None,
    Floor,
    Ceil,
    HalfUp,
}

impl RoundMode {
    pub fn parse(raw: Option<&str>) -> Result<Self, &'static str> {
        match raw.map(str::trim) {
            None | Some("") | Some("none") => Ok(Self::None),
            Some("floor") => Ok(Self::Floor),
            Some("ceil") => Ok(Self::Ceil),
            Some("round") => Ok(Self::HalfUp),
            Some(_) => Err("invalid_round_mode"),
        }
    }
}

/// Deterministic evaluation result formatted for both machine parsing and human grounding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MathResult {
    pub expression: String,
    pub result: String,
    pub formatted: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Token {
    Num(i128),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    LParen,
    RParen,
}

/// Evaluates an arithmetic expression (`+`, `-`, `*`, `/`, `()`, unary `+/-`, postfix `%`)
/// using fixed-point scaled decimal (`10^-6`) with overflow and division-by-zero checks.
pub fn eval(expression: &str, mode: RoundMode) -> Result<MathResult, &'static str> {
    let trimmed = expression.trim();
    if trimmed.is_empty() {
        return Err("empty_expression");
    }
    if trimmed.len() > MAX_EXPR_BYTES {
        return Err("expression_too_long");
    }
    let tokens = tokenize(trimmed)?;
    if tokens.is_empty() {
        return Err("empty_expression");
    }
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        depth: 0,
    };
    let raw = parser.parse_expr()?;
    if parser.pos != parser.tokens.len() {
        return Err("unexpected_token");
    }
    let rounded = apply_round(raw, mode)?;
    let plain = format_scaled(rounded);
    let grouped = format_grouped(&plain);
    Ok(MathResult {
        expression: trimmed.to_owned(),
        result: plain,
        formatted: grouped,
    })
}

fn tokenize(input: &str) -> Result<Vec<Token>, &'static str> {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if out.len() >= MAX_TOKENS {
            return Err("too_many_tokens");
        }
        match b {
            b'+' => {
                out.push(Token::Plus);
                i += 1;
            }
            b'-' => {
                out.push(Token::Minus);
                i += 1;
            }
            b'*' => {
                out.push(Token::Star);
                i += 1;
            }
            b'/' => {
                out.push(Token::Slash);
                i += 1;
            }
            b'%' => {
                out.push(Token::Percent);
                i += 1;
            }
            b'(' => {
                out.push(Token::LParen);
                i += 1;
            }
            b')' => {
                out.push(Token::RParen);
                i += 1;
            }
            b'0'..=b'9' | b'.' => {
                let start = i;
                let mut seen_dot = false;
                let mut digits = 0usize;
                while i < bytes.len() {
                    match bytes[i] {
                        b'0'..=b'9' => {
                            digits += 1;
                            i += 1;
                        }
                        b',' if !seen_dot => {
                            i += 1;
                        }
                        b'.' if !seen_dot => {
                            seen_dot = true;
                            i += 1;
                        }
                        _ => break,
                    }
                }
                if digits == 0 {
                    return Err("invalid_number");
                }
                let slice = &input[start..i];
                let num = parse_scaled(slice)?;
                out.push(Token::Num(num));
            }
            _ => return Err("invalid_character"),
        }
    }
    Ok(out)
}

fn parse_scaled(raw: &str) -> Result<i128, &'static str> {
    let clean: String = raw.chars().filter(|&c| c != ',').collect();
    let (int_part, frac_part) = match clean.split_once('.') {
        Some((a, b)) => (a, b),
        None => (clean.as_str(), ""),
    };
    let int_val: i128 = if int_part.is_empty() {
        0
    } else {
        int_part.parse::<i128>().map_err(|_| "number_overflow")?
    };
    let mut scaled = int_val.checked_mul(SCALE).ok_or("number_overflow")?;
    if !frac_part.is_empty() {
        let mut frac_val: i128 = 0;
        let mut weight = SCALE / 10;
        for ch in frac_part.bytes() {
            if !ch.is_ascii_digit() {
                return Err("invalid_number");
            }
            if weight == 0 {
                return Err("precision_exceeded");
            }
            frac_val = frac_val
                .checked_add(i128::from(ch - b'0') * weight)
                .ok_or("number_overflow")?;
            weight /= 10;
        }
        scaled = scaled.checked_add(frac_val).ok_or("number_overflow")?;
    }
    Ok(scaled)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn parse_expr(&mut self) -> Result<i128, &'static str> {
        let mut left = self.parse_term()?;
        while let Some(tok) = self.peek() {
            match tok {
                Token::Plus => {
                    self.pos += 1;
                    let right = self.parse_term()?;
                    left = left.checked_add(right).ok_or("overflow")?;
                }
                Token::Minus => {
                    self.pos += 1;
                    let right = self.parse_term()?;
                    left = left.checked_sub(right).ok_or("overflow")?;
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_term(&mut self) -> Result<i128, &'static str> {
        let mut left = self.parse_unary()?;
        while let Some(tok) = self.peek() {
            match tok {
                Token::Star => {
                    self.pos += 1;
                    let right = self.parse_unary()?;
                    left = mul_scaled(left, right)?;
                }
                Token::Slash => {
                    self.pos += 1;
                    let right = self.parse_unary()?;
                    left = div_scaled(left, right)?;
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<i128, &'static str> {
        if self.depth >= MAX_DEPTH {
            return Err("expression_too_deep");
        }
        match self.peek() {
            Some(Token::Plus) => {
                self.pos += 1;
                self.depth += 1;
                let res = self.parse_unary();
                self.depth -= 1;
                res
            }
            Some(Token::Minus) => {
                self.pos += 1;
                self.depth += 1;
                let val = self.parse_unary()?;
                self.depth -= 1;
                val.checked_neg().ok_or("overflow")
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> Result<i128, &'static str> {
        let mut val = self.parse_primary()?;
        while matches!(self.peek(), Some(Token::Percent)) {
            self.pos += 1;
            val = div_scaled(val, 100 * SCALE)?;
        }
        Ok(val)
    }

    fn parse_primary(&mut self) -> Result<i128, &'static str> {
        match self.peek() {
            Some(Token::Num(n)) => {
                let v = *n;
                self.pos += 1;
                Ok(v)
            }
            Some(Token::LParen) => {
                if self.depth >= MAX_DEPTH {
                    return Err("expression_too_deep");
                }
                self.pos += 1;
                self.depth += 1;
                let inner = self.parse_expr()?;
                self.depth -= 1;
                match self.peek() {
                    Some(Token::RParen) => {
                        self.pos += 1;
                        Ok(inner)
                    }
                    _ => Err("unclosed_paren"),
                }
            }
            _ => Err("unexpected_token"),
        }
    }
}

fn mul_scaled(a: i128, b: i128) -> Result<i128, &'static str> {
    let neg = (a < 0) ^ (b < 0);
    let prod = a
        .unsigned_abs()
        .checked_mul(b.unsigned_abs())
        .ok_or("overflow")?;
    let scale = SCALE as u128;
    let q = prod / scale;
    let rem = prod % scale;
    let rounded = if rem >= scale - rem {
        q.checked_add(1).ok_or("overflow")?
    } else {
        q
    };
    let out = i128::try_from(rounded).map_err(|_| "overflow")?;
    if neg {
        out.checked_neg().ok_or("overflow")
    } else {
        Ok(out)
    }
}

fn div_scaled(a: i128, b: i128) -> Result<i128, &'static str> {
    if b == 0 {
        return Err("division_by_zero");
    }
    let neg = (a < 0) ^ (b < 0);
    let num = a
        .unsigned_abs()
        .checked_mul(SCALE as u128)
        .ok_or("overflow")?;
    let den = b.unsigned_abs();
    let q = num / den;
    let rem = num % den;
    let rounded = if rem >= den - rem {
        q.checked_add(1).ok_or("overflow")?
    } else {
        q
    };
    let out = i128::try_from(rounded).map_err(|_| "overflow")?;
    if neg {
        out.checked_neg().ok_or("overflow")
    } else {
        Ok(out)
    }
}

fn apply_round(val: i128, mode: RoundMode) -> Result<i128, &'static str> {
    let rem = val % SCALE;
    if rem == 0 || mode == RoundMode::None {
        return Ok(val);
    }
    let trunc = val - rem;
    let out = match mode {
        RoundMode::None => val,
        RoundMode::Floor => {
            if val < 0 {
                trunc.checked_sub(SCALE).ok_or("overflow")?
            } else {
                trunc
            }
        }
        RoundMode::Ceil => {
            if val > 0 {
                trunc.checked_add(SCALE).ok_or("overflow")?
            } else {
                trunc
            }
        }
        RoundMode::HalfUp => {
            if rem.abs() * 2 >= SCALE {
                if val >= 0 {
                    trunc.checked_add(SCALE).ok_or("overflow")?
                } else {
                    trunc.checked_sub(SCALE).ok_or("overflow")?
                }
            } else {
                trunc
            }
        }
    };
    Ok(out)
}

fn format_scaled(val: i128) -> String {
    let neg = val < 0;
    let abs = val.unsigned_abs();
    let int_part = abs / (SCALE as u128);
    let frac_part = abs % (SCALE as u128);
    let prefix = if neg && abs > 0 { "-" } else { "" };
    if frac_part == 0 {
        return format!("{prefix}{int_part}");
    }
    let mut frac = format!("{frac_part:06}");
    while frac.ends_with('0') {
        frac.pop();
    }
    format!("{prefix}{int_part}.{frac}")
}

fn format_grouped(plain: &str) -> String {
    let (neg, rest) = match plain.strip_prefix('-') {
        Some(r) => ("-", r),
        None => ("", plain),
    };
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    let mut grouped = String::with_capacity(int_part.len() + int_part.len() / 3);
    for (idx, ch) in int_part.chars().enumerate() {
        if idx > 0 && (int_part.len() - idx).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    match frac_part {
        Some(f) => format!("{neg}{grouped}.{f}"),
        None => format!("{neg}{grouped}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_multi_step_refund_and_percent_expressions() {
        let r = eval("189,000 - 90,000 - 3,000", RoundMode::None).unwrap();
        assert_eq!(r.result, "96000");
        assert_eq!(r.formatted, "96,000");

        let pct = eval("129000 * (1 - 15%)", RoundMode::HalfUp).unwrap();
        assert_eq!(pct.result, "109650");
        assert_eq!(pct.formatted, "109,650");

        let exact = eval("0.1 + 0.2", RoundMode::None).unwrap();
        assert_eq!(exact.result, "0.3");
    }

    #[test]
    fn handles_rounding_and_error_bounds() {
        assert_eq!(eval("10 / 3", RoundMode::Floor).unwrap().result, "3");
        assert_eq!(eval("10 / 3", RoundMode::Ceil).unwrap().result, "4");
        assert_eq!(eval("10 / 4", RoundMode::HalfUp).unwrap().result, "3");
        assert_eq!(eval("10 / 0", RoundMode::None), Err("division_by_zero"));
        assert_eq!(eval("1 + foo", RoundMode::None), Err("invalid_character"));
        assert_eq!(eval("(1 + 2", RoundMode::None), Err("unclosed_paren"));
    }

    #[test]
    fn handles_all_signed_division_and_multiplication_combinations() {
        assert_eq!(eval("1 / 2", RoundMode::None).unwrap().result, "0.5");
        assert_eq!(eval("1 / -2", RoundMode::None).unwrap().result, "-0.5");
        assert_eq!(eval("-1 / 2", RoundMode::None).unwrap().result, "-0.5");
        assert_eq!(eval("-1 / -2", RoundMode::None).unwrap().result, "0.5");
        assert_eq!(eval("1 / -3", RoundMode::None).unwrap().result, "-0.333333");
        assert_eq!(eval("-2 / -3", RoundMode::None).unwrap().result, "0.666667");
        assert_eq!(eval("2 / -3", RoundMode::None).unwrap().result, "-0.666667");
        assert_eq!(eval("-5 * 0.5", RoundMode::None).unwrap().result, "-2.5");
        assert_eq!(eval("-5 * -0.5", RoundMode::None).unwrap().result, "2.5");
    }
}
