use serde_json::{json, Map, Number, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;

type Failed = (&'static str, String);

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Number(String),
    String(String),
    Ident(String),
    Op(String),
    End,
}

/// The largest value an expression may make: its values, list items and bytes of text, nested ones too.
const MAX_VALUE_SIZE: usize = 100_000;
/// The work of one evaluation: each value made or copied counts with its size, each comprehension
/// pass with its length. It bounds the time and, with the size limit, the memory.
const MAX_WORK: usize = 5_000_000;
/// How deep a value may hold lists and dicts in each other, so that walking it fits any thread's stack.
const MAX_VALUE_DEPTH: usize = 100;

/// Counts `value` against what is left of the work.
fn charge(value: &Value, work: &mut usize) -> Result<(), (&'static str, String)> {
    let mut size = 0;
    add_size(value, &mut size)?;
    spend(size, work)
}
fn spend(amount: usize, work: &mut usize) -> Result<(), (&'static str, String)> {
    *work = work.checked_sub(amount).ok_or((
        "ValueError",
        "Evaluation step limit of 5,000,000 exceeded".to_string(),
    ))?;
    Ok(())
}
/// Stops as soon as the size is over the limit.
fn add_size(value: &Value, size: &mut usize) -> Result<(), Failed> {
    add_nested(value, size, 0)
}
fn add_nested(value: &Value, size: &mut usize, depth: usize) -> Result<(), Failed> {
    if depth > MAX_VALUE_DEPTH {
        return Err(("ValueError", "Value nesting limit exceeded".to_string()));
    }
    *size += match value {
        Value::String(text) => 1 + text.len(),
        _ => 1,
    };
    if *size > MAX_VALUE_SIZE {
        return Err(too_large());
    }
    match value {
        Value::Array(items) => items
            .iter()
            .try_for_each(|item| add_nested(item, size, depth + 1)),
        Value::Object(entries) => entries.iter().try_for_each(|(key, item)| {
            *size += key.len();
            add_nested(item, size, depth + 1)
        }),
        _ => Ok(()),
    }
}
fn too_large() -> Failed {
    ("ValueError", "Value size limit of 100,000 exceeded".into())
}

pub fn evaluate(source: &str) -> String {
    if source.len() > 16_384 {
        return "Error: ValueError: Code input exceeds the 16 KiB limit.".into();
    }
    match evaluate_inner(source) {
        Ok(text) => text,
        Err((kind, message)) => format!("Error: {kind}: {message}"),
    }
}

fn evaluate_inner(source: &str) -> Result<String, (&'static str, String)> {
    let mut env = BTreeMap::new();
    let mut output = Vec::new();
    let mut work = MAX_WORK;
    let statements = split_statements(source)?;
    if statements.join("\n").len() > 16_384 {
        return Err(("ValueError", "Code input exceeds the 16 KiB limit.".into()));
    }
    let mut last = Value::Null;
    for statement in statements {
        let line = statement.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((name, rhs)) = assignment(line) {
            if !valid_ident(name) {
                return Err((
                    "ValueError",
                    "Assignments may target simple variable names only".into(),
                ));
            }
            let mut parser = Parser::new(rhs, &mut env, &mut output, &mut work)?;
            last = parser.parse_expression(0)?;
            parser.expect_end()?;
            env.insert(name.to_string(), last.clone());
            last = Value::Null;
        } else {
            let mut parser = Parser::new(line, &mut env, &mut output, &mut work)?;
            last = parser.parse_expression(0)?;
            parser.expect_end()?;
        }
    }
    let printed = output.join("\n");
    let result = if !last.is_null() {
        py_repr(&last)
    } else {
        String::new()
    };
    Ok(if !printed.is_empty() && !result.is_empty() {
        format!("{printed}\n=> {result}")
    } else if !result.is_empty() {
        result
    } else if !printed.is_empty() {
        printed
    } else {
        "(evaluated with no output)".into()
    })
}

fn split_statements(source: &str) -> Result<Vec<String>, (&'static str, String)> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut depth = 0i32;
    let mut quote = None;
    let mut escape = false;
    for ch in source.chars() {
        if let Some(q) = quote {
            buf.push(ch);
            if closes(ch, q, &mut escape) {
                quote = None;
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            buf.push(ch);
        } else if matches!(ch, '(' | '[' | '{') {
            depth += 1;
            buf.push(ch);
        } else if matches!(ch, ')' | ']' | '}') {
            depth -= 1;
            buf.push(ch);
            if depth < 0 {
                return Err(("SyntaxError", "unmatched closing delimiter".into()));
            }
        } else if ch == '\n' && depth == 0 {
            out.push(std::mem::take(&mut buf));
        } else {
            buf.push(ch);
        }
    }
    if quote.is_some() || depth != 0 {
        return Err(("SyntaxError", "unterminated expression".into()));
    }
    if !buf.trim().is_empty() {
        out.push(buf);
    }
    if out.iter().map(|s| s.len()).sum::<usize>() > 16_384 {
        return Err(("ValueError", "Code input exceeds the 16 KiB limit.".into()));
    }
    Ok(out)
}

/// Whether `ch` ends a string opened with `quote`; `escaped` says that a backslash before it takes it literally.
fn closes(ch: char, quote: char, escaped: &mut bool) -> bool {
    if std::mem::take(escaped) {
        return false;
    }
    *escaped = ch == '\\';
    ch == quote
}

fn assignment(line: &str) -> Option<(&str, &str)> {
    let mut quote = None;
    let mut depth = 0i32;
    let mut escape = false;
    let bytes = line.as_bytes();
    for i in 0..bytes.len() {
        let c = bytes[i] as char;
        if let Some(q) = quote {
            if closes(c, q, &mut escape) {
                quote = None;
            }
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
        } else if matches!(c, '(' | '[' | '{') {
            depth += 1;
        } else if matches!(c, ')' | ']' | '}') {
            depth -= 1;
        } else if c == '='
            && depth == 0
            && bytes.get(i + 1) != Some(&b'=')
            && (i == 0 || !matches!(bytes[i - 1], b'=' | b'<' | b'>' | b'!'))
        {
            return Some((line[..i].trim(), line[i + 1..].trim()));
        }
    }
    None
}
fn valid_ident(s: &str) -> bool {
    let mut c = s.chars();
    c.next()
        .is_some_and(|x| x == '_' || x.is_ascii_alphabetic())
        && c.all(|x| x == '_' || x.is_ascii_alphanumeric())
}

/// The precedence of `**`, above that of every other binary operator.
const POWER: u8 = 6;
/// The precedence of `==`, `<`, `in` and the other comparisons, which chain.
const COMPARISON: u8 = 3;

struct Parser<'a> {
    tokens: Vec<Token>,
    index: usize,
    env: &'a mut BTreeMap<String, Value>,
    output: &'a mut Vec<String>,
    depth: usize,
    work: &'a mut usize,
    /// Read for its syntax only: nothing is looked up or run.
    skip: bool,
}
impl<'a> Parser<'a> {
    fn new(
        s: &str,
        env: &'a mut BTreeMap<String, Value>,
        output: &'a mut Vec<String>,
        work: &'a mut usize,
    ) -> Result<Self, (&'static str, String)> {
        Ok(Self {
            tokens: tokenize(s)?,
            index: 0,
            env,
            output,
            depth: 0,
            work,
            skip: false,
        })
    }
    fn peek(&self) -> &Token {
        self.tokens.get(self.index).unwrap_or(&Token::End)
    }
    fn pop(&mut self) -> Token {
        let t = self.peek().clone();
        self.index += 1;
        t
    }
    fn eat(&mut self, s: &str) -> bool {
        if matches!(self.peek(),Token::Op(x) if x==s) {
            self.index += 1;
            true
        } else {
            false
        }
    }
    fn expect(&mut self, s: &str) -> Result<(), (&'static str, String)> {
        if self.eat(s) {
            Ok(())
        } else {
            Err(("SyntaxError", format!("expected '{s}'")))
        }
    }
    fn expect_end(&self) -> Result<(), (&'static str, String)> {
        if matches!(self.peek(), Token::End) {
            Ok(())
        } else {
            Err(("SyntaxError", "invalid syntax".into()))
        }
    }
    /// The value `make` gives, unless this side is only read.
    fn run(
        &self,
        make: impl FnOnce() -> Result<Value, (&'static str, String)>,
    ) -> Result<Value, (&'static str, String)> {
        if self.skip {
            Ok(Value::Null)
        } else {
            make()
        }
    }
    fn parse_expression(&mut self, min: u8) -> Result<Value, (&'static str, String)> {
        self.depth += 1;
        if self.depth > 100 {
            return Err(("ValueError", "Expression nesting limit exceeded".into()));
        }
        let mut left = self.prefix()?;
        charge(&left, self.work)?;
        while let Some((prec, op, right_assoc)) = self.binary_op() {
            if prec < min {
                break;
            }
            self.pop();
            if op == "not in" {
                self.pop();
            }
            if prec == COMPARISON {
                left = self.comparisons(left, op)?;
                charge(&left, self.work)?;
                continue;
            }
            // `and` and `or` give one of their sides, and the second is not run when the first decides
            let decided = (op == "or" && truthy(&left)) || (op == "and" && !truthy(&left));
            let skipped = self.skip;
            self.skip |= decided;
            let right = self.parse_expression(if right_assoc { prec } else { prec + 1 });
            self.skip = skipped;
            let right = right?;
            left = match op {
                _ if decided => left,
                "and" | "or" => right,
                _ => self.run(|| apply(op, left, right))?,
            };
            charge(&left, self.work)?;
        }
        self.depth -= 1;
        Ok(left)
    }
    /// `a < b < c` is `a < b and b < c`, with `b` worked out once and `c` not at all after a false pair.
    fn comparisons(&mut self, mut left: Value, mut op: &'static str) -> Result<Value, Failed> {
        let mut holds = true;
        loop {
            let skipped = self.skip;
            self.skip |= !holds;
            let right = self.parse_expression(COMPARISON + 1);
            self.skip = skipped;
            let right = right?;
            if holds && !self.skip {
                holds = compare(op, &left, &right, self.work)?;
            }
            left = right;
            match self.binary_op() {
                Some((COMPARISON, next, _)) => {
                    self.pop();
                    if next == "not in" {
                        self.pop();
                    }
                    op = next;
                }
                _ => break,
            }
        }
        self.run(|| Ok(Value::Bool(holds)))
    }
    fn binary_op(&self) -> Option<(u8, &'static str, bool)> {
        match self.peek() {
            Token::Op(s) => Some(match s.as_str() {
                "not" if matches!(self.tokens.get(self.index + 1), Some(Token::Op(x)) if x == "in") => {
                    (COMPARISON, "not in", false)
                }
                "or" => (1, "or", false),
                "and" => (2, "and", false),
                "==" => (COMPARISON, "==", false),
                "!=" => (COMPARISON, "!=", false),
                "<" => (COMPARISON, "<", false),
                "<=" => (COMPARISON, "<=", false),
                ">" => (COMPARISON, ">", false),
                ">=" => (COMPARISON, ">=", false),
                "in" => (COMPARISON, "in", false),
                "+" => (4, "+", false),
                "-" => (4, "-", false),
                "*" => (5, "*", false),
                "/" => (5, "/", false),
                "//" => (5, "//", false),
                "%" => (5, "%", false),
                "**" => (POWER, "**", true),
                _ => return None,
            }),
            _ => None,
        }
    }
    fn prefix(&mut self) -> Result<Value, (&'static str, String)> {
        if self.eat("-") {
            // the one integer whose positive form does not fit
            if matches!(self.peek(), Token::Number(s) if s == "9223372036854775808")
                && !matches!(self.tokens.get(self.index + 1), Some(Token::Op(s)) if s == "**")
            {
                self.pop();
                return Ok(json!(i64::MIN));
            }
            // `**` binds tighter than the sign: -2 ** 2 is -4
            let value = self.parse_expression(POWER)?;
            return self.run(|| number_unary(value, true));
        }
        if self.eat("+") {
            let value = self.parse_expression(POWER)?;
            return self.run(|| number_unary(value, false));
        }
        if self.eat("not") {
            return Ok(Value::Bool(!truthy(&self.parse_expression(COMPARISON)?)));
        }
        let value = match self.pop() {
            Token::Number(s) => parse_number(&s)?,
            Token::String(s) => Value::String(s),
            Token::Ident(s) => match s.as_str() {
                "True" => Value::Bool(true),
                "False" => Value::Bool(false),
                "None" => Value::Null,
                _ if self.eat("(") => self.call(&s)?,
                _ => return self.name(&s),
            },
            Token::Op(s) if s == "(" => {
                let v = self.parse_expression(0)?;
                self.expect(")")?;
                v
            }
            Token::Op(s) if s == "[" => self.array()?,
            Token::Op(s) if s == "{" => self.object()?,
            _ => return Err(("SyntaxError", "invalid syntax".into())),
        };
        let subscripts = self.subscripts()?;
        if subscripts.is_empty() || self.skip {
            return Ok(value);
        }
        subscripted(&value, &subscripts, self.work)
    }
    /// A variable and what is subscripted from it. Only what is given is copied out of the variable.
    fn name(&mut self, name: &str) -> Result<Value, Failed> {
        let unknown = || ("NameError", format!("name '{name}' is not defined"));
        if !self.skip && !self.env.contains_key(name) {
            return Err(unknown());
        }
        let subscripts = self.subscripts()?;
        if self.skip {
            return Ok(Value::Null);
        }
        let value = self.env.get(name).ok_or_else(unknown)?;
        if subscripts.is_empty() {
            return Ok(value.clone());
        }
        subscripted(value, &subscripts, self.work)
    }
    fn subscripts(&mut self) -> Result<Vec<Subscript>, Failed> {
        let mut all = Vec::new();
        while self.eat("[") {
            let start = self.bound()?;
            let subscript = if self.eat(":") {
                let stop = self.bound()?;
                let step = if self.eat(":") { self.bound()? } else { None };
                Subscript::Slice(start, stop, step)
            } else {
                Subscript::Item(start.ok_or(("SyntaxError", "invalid syntax".into()))?)
            };
            self.expect("]")?;
            all.push(subscript);
        }
        Ok(all)
    }
    /// One part of a subscript, `None` where it is left out.
    fn bound(&mut self) -> Result<Option<Value>, Failed> {
        match self.peek() {
            Token::Op(s) if s == ":" || s == "]" => Ok(None),
            _ => self.parse_expression(0).map(Some),
        }
    }
    fn array(&mut self) -> Result<Value, (&'static str, String)> {
        if self.eat("]") {
            return Ok(json!([]));
        }
        let expression_start = self.index;
        if let Some(for_index) = self.find_comprehension_for() {
            let expression_tokens = self.tokens[expression_start..for_index].to_vec();
            self.index = for_index + 1;
            let var = match self.pop() {
                Token::Ident(v) => v,
                _ => return Err(("SyntaxError", "invalid comprehension target".into())),
            };
            self.expect("in")?;
            let iterable = self.parse_expression(0)?;
            let items = if self.skip {
                Vec::new()
            } else {
                items_of(iterable)?
            };
            let has_filter = self.eat("if");
            let filter_start = self.index;
            let filter_end = if has_filter {
                let mut depth = 0i32;
                let mut i = filter_start;
                while i < self.tokens.len() {
                    match &self.tokens[i] {
                        Token::Op(s) if s == "[" || s == "(" || s == "{" => depth += 1,
                        Token::Op(s) if s == "]" && depth == 0 => break,
                        Token::Op(s) if s == "]" || s == ")" || s == "}" => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                i
            } else {
                self.index
            };
            let filter_tokens = if has_filter {
                self.tokens[filter_start..filter_end].to_vec()
            } else {
                Vec::new()
            };
            self.index = filter_end;
            self.expect("]")?;
            if items.len() > 10_000 {
                return Err(("ValueError", "range is limited to 10,000 items".into()));
            }
            let mut results = Vec::new();
            let mut size = 1;
            for item in items {
                let prior = self.env.insert(var.clone(), item);
                let include = !has_filter
                    || truthy(&eval_tokens(
                        filter_tokens.clone(),
                        self.depth,
                        self.env,
                        self.output,
                        self.work,
                    )?);
                if include {
                    let value = eval_tokens(
                        expression_tokens.clone(),
                        self.depth,
                        self.env,
                        self.output,
                        self.work,
                    )?;
                    add_size(&value, &mut size)?;
                    results.push(value);
                }
                restore(self.env, &var, prior);
            }
            return Ok(Value::Array(results));
        }
        // Counted as they are made: a list that would be too large is not built first.
        let mut size = 1;
        let first = self.parse_expression(0)?;
        add_size(&first, &mut size)?;
        let mut values = vec![first];
        while self.eat(",") {
            if self.eat("]") {
                return Ok(Value::Array(values));
            }
            let value = self.parse_expression(0)?;
            add_size(&value, &mut size)?;
            values.push(value);
        }
        self.expect("]")?;
        Ok(Value::Array(values))
    }
    fn find_comprehension_for(&self) -> Option<usize> {
        let mut depth = 0i32;
        for (i, token) in self.tokens.iter().enumerate().skip(self.index) {
            match token {
                Token::Op(s) if s == "[" || s == "(" || s == "{" => depth += 1,
                Token::Op(s) if s == "]" && depth == 0 => return None,
                Token::Op(s) if s == "]" || s == ")" || s == "}" => depth -= 1,
                Token::Op(s) if s == "for" && depth == 0 => return Some(i),
                _ => {}
            }
        }
        None
    }
    fn object(&mut self) -> Result<Value, (&'static str, String)> {
        let mut m = Map::new();
        if self.eat("}") {
            return Ok(Value::Object(m));
        }
        let mut size = 1;
        loop {
            let k = self.parse_expression(0)?;
            self.expect(":")?;
            let v = self.parse_expression(0)?;
            add_size(&k, &mut size)?;
            add_size(&v, &mut size)?;
            let key = match key_of(&m, &k, self.work)? {
                Some(there) => there,
                None => new_key(&k)?,
            };
            m.insert(key, v);
            if self.eat("}") {
                break;
            }
            self.expect(",")?;
            if self.eat("}") {
                break;
            }
        }
        Ok(Value::Object(m))
    }
    fn call(&mut self, name: &str) -> Result<Value, (&'static str, String)> {
        let mut a = Vec::new();
        // The arguments together hold no more than one value may, and so what a builtin makes of them stays small.
        let mut size = 0;
        if !self.eat(")") {
            loop {
                let value = self.parse_expression(0)?;
                add_size(&value, &mut size)?;
                a.push(value);
                if self.eat(")") {
                    break;
                }
                self.expect(",")?;
            }
        }
        if self.skip {
            return Ok(Value::Null);
        }
        builtin(name, a, self.output)
    }
}
fn restore(env: &mut BTreeMap<String, Value>, name: &str, prior: Option<Value>) {
    if let Some(v) = prior {
        env.insert(name.into(), v);
    } else {
        env.remove(name);
    }
}
/// `depth`: how deeply the comprehension lies already, which its body counts on from.
fn eval_tokens(
    mut tokens: Vec<Token>,
    depth: usize,
    env: &mut BTreeMap<String, Value>,
    output: &mut Vec<String>,
    work: &mut usize,
) -> Result<Value, (&'static str, String)> {
    spend(tokens.len(), work)?;
    tokens.push(Token::End);
    let mut p = Parser {
        tokens,
        index: 0,
        env,
        output,
        depth,
        work,
        skip: false,
    };
    let value = p.parse_expression(0)?;
    p.expect_end()?;
    Ok(value)
}

fn tokenize(s: &str) -> Result<Vec<Token>, (&'static str, String)> {
    let c = s.chars().collect::<Vec<_>>();
    let mut i = 0;
    let mut o = Vec::new();
    while i < c.len() {
        if c[i].is_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        if c[i].is_ascii_digit() {
            i += 1;
            while i < c.len() && (c[i].is_ascii_digit() || c[i] == '.') {
                i += 1
            }
            o.push(Token::Number(c[start..i].iter().collect()));
        } else if c[i] == '\'' || c[i] == '"' {
            let q = c[i];
            i += 1;
            let mut s = String::new();
            while i < c.len() && c[i] != q {
                if c[i] == '\\' && i + 1 < c.len() {
                    i += 1;
                    s.push(match c[i] {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        x => x,
                    });
                } else {
                    s.push(c[i]);
                }
                i += 1;
            }
            if i == c.len() {
                return Err(("SyntaxError", "unterminated string literal".into()));
            }
            i += 1;
            o.push(Token::String(s));
        } else if c[i] == '_' || c[i].is_ascii_alphabetic() {
            i += 1;
            while i < c.len() && (c[i] == '_' || c[i].is_ascii_alphanumeric()) {
                i += 1
            }
            let s = c[start..i].iter().collect::<String>();
            if matches!(s.as_str(), "and" | "or" | "not" | "in" | "for" | "if") {
                o.push(Token::Op(s))
            } else {
                o.push(Token::Ident(s))
            }
        } else {
            let two = if i + 1 < c.len() {
                c[i..=i + 1].iter().collect::<String>()
            } else {
                String::new()
            };
            if matches!(two.as_str(), "**" | "//" | "==" | "!=" | "<=" | ">=") {
                o.push(Token::Op(two));
                i += 2;
            } else if "+-*/%()[]{}:,<>".contains(c[i]) {
                o.push(Token::Op(c[i].to_string()));
                i += 1
            } else {
                return Err(("SyntaxError", format!("unexpected character '{}'", c[i])));
            }
        }
        if o.len() > 1000 {
            return Err(("ValueError", "Expression complexity limit exceeded".into()));
        }
    }
    o.push(Token::End);
    Ok(o)
}
fn parse_number(s: &str) -> Result<Value, (&'static str, String)> {
    if let Ok(i) = s.parse::<i64>() {
        Ok(json!(i))
    } else if s.bytes().all(|b| b.is_ascii_digit()) {
        Err(("OverflowError", "integer literal out of range".into()))
    } else if let Ok(f) = s.parse::<f64>() {
        Number::from_f64(f)
            .map(Value::Number)
            .ok_or(("ValueError", "non-finite number".into()))
    } else {
        Err(("SyntaxError", "invalid numeric literal".into()))
    }
}
fn number_unary(v: Value, neg: bool) -> Result<Value, (&'static str, String)> {
    let v = as_number(v);
    if let (false, Some(integer)) = (neg, v.as_i64()) {
        return Ok(json!(integer));
    }
    if neg {
        if let Some(integer) = v.as_i64() {
            return integer
                .checked_neg()
                .map(|value| json!(value))
                .ok_or(("OverflowError", "numeric result out of range".into()));
        }
    }
    let n = as_f64(&v)?;
    Number::from_f64(if neg { -n } else { n })
        .map(Value::Number)
        .ok_or(("ValueError", "non-finite number".into()))
}
fn as_f64(v: &Value) -> Result<f64, (&'static str, String)> {
    v.as_f64()
        .ok_or(("TypeError", "numeric operation requires numbers".into()))
}
fn compare(op: &str, a: &Value, b: &Value, work: &mut usize) -> Result<bool, Failed> {
    match op {
        "==" => return Ok(equal(a, b)),
        "!=" => return Ok(!equal(a, b)),
        "in" => return contains(b, a, work),
        "not in" => return contains(b, a, work).map(|found| !found),
        _ => {}
    }
    let ordering = compare_values(a, b).ok_or((
        "TypeError",
        "comparison requires values of the same comparable type".into(),
    ))?;
    Ok(match op {
        "<" => ordering.is_lt(),
        "<=" => ordering.is_le(),
        ">" => ordering.is_gt(),
        _ => ordering.is_ge(),
    })
}

fn contains(within: &Value, part: &Value, work: &mut usize) -> Result<bool, Failed> {
    match (within, part) {
        (Value::Array(items), _) => Ok(items.iter().any(|item| equal(item, part))),
        (Value::Object(entries), _) => Ok(key_of(entries, part, work)?.is_some()),
        (Value::String(text), Value::String(part)) => Ok(text.contains(part.as_str())),
        _ => Err((
            "TypeError",
            "`in` cannot search this value for that one".into(),
        )),
    }
}

/// How a dict keeps a key that is not a string, or a string that begins like one: behind a NUL.
fn new_key(key: &Value) -> Result<String, Failed> {
    match key {
        Value::String(text) if !text.starts_with('\0') => Ok(text.clone()),
        Value::String(text) => Ok(format!("\0s{text}")),
        Value::Array(_) | Value::Object(_) => Err(("TypeError", "unhashable type".into())),
        other => Ok(format!("\0{}", py_repr(other))),
    }
}

fn key_value(kept: &str) -> Value {
    let Some(rest) = kept.strip_prefix('\0') else {
        return Value::String(kept.into());
    };
    match rest {
        "None" => Value::Null,
        "True" => Value::Bool(true),
        "False" => Value::Bool(false),
        _ => match rest.strip_prefix('s') {
            Some(text) => Value::String(text.into()),
            None => serde_json::from_str(rest).unwrap_or(Value::Null),
        },
    }
}

/// The key of `entries` that equals `key`, as Python finds it: `1`, `1.0` and `True` are one key.
fn key_of(
    entries: &Map<String, Value>,
    key: &Value,
    work: &mut usize,
) -> Result<Option<String>, Failed> {
    let kept = new_key(key)?;
    if key.is_string() || entries.contains_key(&kept) {
        return Ok(entries.contains_key(&kept).then_some(kept));
    }
    spend(entries.len(), work)?;
    Ok((entries.keys())
        .find(|kept| equal(&key_value(kept), key))
        .cloned())
}

/// What a `for` or a builtin goes through: a list's items, a string's characters, a dict's keys.
fn items_of(value: Value) -> Result<Vec<Value>, Failed> {
    match value {
        Value::Array(items) => Ok(items),
        Value::String(text) => Ok(text.chars().map(|c| json!(c.to_string())).collect()),
        Value::Object(entries) => Ok(entries.keys().map(|key| key_value(key)).collect()),
        _ => Err(("TypeError", "object is not iterable".into())),
    }
}

/// `True` and `False` count as 1 and 0.
fn as_number(value: Value) -> Value {
    match value {
        Value::Bool(truth) => json!(u8::from(truth)),
        other => other,
    }
}

/// `'ab' * 3` and `[1] * 3`, refused before it is built when it would be too large.
fn repeat(value: &Value, times: i64) -> Result<Value, Failed> {
    let mut size = 0;
    add_size(value, &mut size)?;
    let times = usize::try_from(times).unwrap_or(0);
    if size.saturating_mul(times) > MAX_VALUE_SIZE {
        return Err(too_large());
    }
    Ok(match value {
        Value::String(text) => json!(text.repeat(times)),
        Value::Array(items) => {
            let all = items.iter().cycle().take(items.len() * times);
            Value::Array(all.cloned().collect())
        }
        _ => Value::Null,
    })
}

fn apply(op: &str, a: Value, b: Value) -> Result<Value, Failed> {
    if op == "*" {
        let times = |value: &Value| as_number(value.clone()).as_i64();
        match (&a, &b) {
            (Value::String(_) | Value::Array(_), _) => {
                if let Some(times) = times(&b) {
                    return repeat(&a, times);
                }
            }
            (_, Value::String(_) | Value::Array(_)) => {
                if let Some(times) = times(&a) {
                    return repeat(&b, times);
                }
            }
            _ => {}
        }
    }
    match op {
        "+" if a.is_string() && b.is_string() => Ok(json!(format!(
            "{}{}",
            a.as_str().unwrap(),
            b.as_str().unwrap()
        ))),
        "+" if a.is_array() && b.is_array() => {
            let (Value::Array(mut a), Value::Array(b)) = (a, b) else {
                return Err(("TypeError", "can only concatenate lists".into()));
            };
            a.extend(b);
            Ok(Value::Array(a))
        }
        "+" | "-" | "*" | "/" | "//" | "%" | "**" => {
            let (a, b) = (as_number(a), as_number(b));
            if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
                // `/` and a negative power give a float, as in Python
                if op != "/" && !(op == "**" && y < 0) {
                    return integer_op(op, x, y).map(|value| json!(value));
                }
            }
            let x = as_f64(&a)?;
            let y = as_f64(&b)?;
            if op == "**" && (!b.as_i64().is_some_and(|n| n.unsigned_abs() <= 1000)) {
                return Err((
                    "ValueError",
                    "Exponent must be an integer literal between -1000 and 1000".into(),
                ));
            }
            if ((op == "/" || op == "//" || op == "%") && y == 0.0)
                || (op == "**" && x == 0.0 && y < 0.0)
            {
                return Err(("ZeroDivisionError", "division by zero".into()));
            }
            float(match op {
                "+" => x + y,
                "-" => x - y,
                "*" => x * y,
                "/" => x / y,
                "//" => float_divmod(x, y).0,
                "%" => float_divmod(x, y).1,
                _ => x.powf(y),
            })
        }
        _ => Err(("ValueError", "unsupported operator".into())),
    }
}

fn float(value: f64) -> Result<Value, (&'static str, String)> {
    Number::from_f64(value)
        .map(Value::Number)
        .ok_or(("OverflowError", "numeric result out of range".into()))
}

fn integer_op(op: &str, x: i64, y: i64) -> Result<i64, (&'static str, String)> {
    if matches!(op, "//" | "%") && y == 0 {
        return Err(("ZeroDivisionError", "division by zero".into()));
    }
    let result = match op {
        "+" => x.checked_add(y),
        "-" => x.checked_sub(y),
        "*" => x.checked_mul(y),
        "//" => floor_div(x, y),
        "%" if x == i64::MIN && y == -1 => Some(0),
        "%" => python_mod(x, y),
        // these three stay small under any exponent
        _ if (-1..=1).contains(&x) => Some(if y == 0 || (x == -1 && y % 2 == 0) {
            1
        } else {
            x
        }),
        _ => u32::try_from(y).ok().and_then(|y| x.checked_pow(y)),
    };
    let what = if matches!(op, "//" | "%") {
        "integer division out of range"
    } else {
        "integer result out of range"
    };
    result.ok_or(("OverflowError", what.into()))
}

/// CPython's `float.__divmod__`: the remainder has the sign of the divisor.
fn float_divmod(x: f64, y: f64) -> (f64, f64) {
    let mut remainder = x % y;
    let mut quotient = (x - remainder) / y;
    if remainder == 0.0 {
        remainder = 0f64.copysign(y);
    } else if (y < 0.0) != (remainder < 0.0) {
        remainder += y;
        quotient -= 1.0;
    }
    let floor = if quotient == 0.0 {
        0f64.copysign(x / y)
    } else if quotient - quotient.floor() > 0.5 {
        quotient.floor() + 1.0
    } else {
        quotient.floor()
    };
    (floor, remainder)
}

/// Python's `==`: numbers and booleans by their value, lists and dicts item by item.
fn equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(_) | Value::Bool(_), Value::Number(_) | Value::Bool(_)) => {
            let number = |value: &Value| match value {
                Value::Bool(truth) => json!(u8::from(*truth)),
                number => number.clone(),
            };
            compare_values(&number(a), &number(b)) == Some(std::cmp::Ordering::Equal)
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| equal(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter().all(|(key, a)| {
                    let other = b.get(key).or_else(|| {
                        let key = key_value(key);
                        let mut others = b.iter();
                        let found = others.find(|(other, _)| equal(&key_value(other), &key));
                        found.map(|(_, value)| value)
                    });
                    other.is_some_and(|b| equal(a, b))
                })
        }
        _ => a == b,
    }
}

/// `round`: halves go to the even neighbour, and without digits the result is an integer.
fn round(value: &Value, digits: Option<&Value>) -> Result<Value, (&'static str, String)> {
    let overflow = || ("OverflowError", "integer result out of range".to_string());
    let digits = match digits {
        None | Some(Value::Null) => None,
        Some(digits) => Some(
            digits
                .as_i64()
                .ok_or(("TypeError", "round digits must be an integer".into()))?,
        ),
    };
    if let Some(integer) = value.as_i64() {
        let places = digits.map_or(0, |digits| digits.min(0).unsigned_abs());
        if places == 0 {
            return Ok(json!(integer));
        }
        // beyond 10^19 every 64-bit integer is nearer to zero than to the next step
        let step = 10i128.pow(places.min(20) as u32);
        let (value, mut steps) = (i128::from(integer), i128::from(integer).div_euclid(step));
        let twice = 2 * (value - steps * step);
        if twice > step || (twice == step && steps % 2 != 0) {
            steps += 1;
        }
        return i64::try_from(steps * step)
            .map(|rounded| json!(rounded))
            .map_err(|_| overflow());
    }
    let number = as_f64(value)?;
    let Some(digits) = digits else {
        let rounded = number.round_ties_even();
        // 2^63 is the first float above every i64
        if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&rounded) {
            return Err(overflow());
        }
        return Ok(json!(rounded as i64));
    };
    if digits >= 0 {
        // formatting rounds the exact binary value, as CPython does
        let text = format!("{number:.*}", digits.min(400) as usize);
        return float(text.parse().unwrap_or(number));
    }
    let step = 10f64.powi(digits.max(-400).unsigned_abs() as i32);
    if step.is_infinite() {
        return float(0f64.copysign(number));
    }
    float((number / step).round_ties_even() * step)
}

fn floor_div(left: i64, right: i64) -> Option<i64> {
    let quotient = left.checked_div(right)?;
    let remainder = left.checked_rem(right)?;
    if remainder != 0 && (left < 0) != (right < 0) {
        quotient.checked_sub(1)
    } else {
        Some(quotient)
    }
}

fn python_mod(left: i64, right: i64) -> Option<i64> {
    let remainder = left.checked_rem(right)?;
    if remainder != 0 && (left < 0) != (right < 0) {
        remainder.checked_add(right)
    } else {
        Some(remainder)
    }
}

enum Subscript {
    Item(Value),
    Slice(Option<Value>, Option<Value>, Option<Value>),
}

/// `value[a][b:c]`: borrowed all the way, so only what is given is copied.
fn subscripted(value: &Value, all: &[Subscript], work: &mut usize) -> Result<Value, Failed> {
    let mut at = Cow::Borrowed(value);
    for subscript in all {
        at = match at {
            Cow::Borrowed(value) => one(value, subscript, work)?,
            Cow::Owned(value) => Cow::Owned(one(&value, subscript, work)?.into_owned()),
        };
    }
    Ok(at.into_owned())
}

fn one<'v>(
    value: &'v Value,
    subscript: &Subscript,
    work: &mut usize,
) -> Result<Cow<'v, Value>, Failed> {
    let integer = |v: &Value| {
        let number = as_number(v.clone()).as_i64();
        number.ok_or(("TypeError", "indices must be integers".into()))
    };
    // A string is read through to find its characters.
    let characters = |text: &str, work: &mut usize| -> Result<Vec<char>, Failed> {
        spend(text.len(), work)?;
        Ok(text.chars().collect())
    };
    match subscript {
        Subscript::Item(i) => match value {
            Value::Object(entries) => key_of(entries, i, work)?
                .and_then(|key| entries.get(&key))
                .map(Cow::Borrowed)
                .ok_or_else(|| ("KeyError", py_repr(i))),
            Value::Array(items) => position(integer(i)?, items.len())
                .map(|at| Cow::Borrowed(&items[at]))
                .ok_or(("IndexError", "list index out of range".into())),
            Value::String(text) => {
                let chars = characters(text, work)?;
                position(integer(i)?, chars.len())
                    .map(|at| Cow::Owned(json!(chars[at].to_string())))
                    .ok_or(("IndexError", "string index out of range".into()))
            }
            _ => Err(("TypeError", "object is not subscriptable".into())),
        },
        Subscript::Slice(start, stop, step) => {
            let bound = |part: &Option<Value>| match part {
                None | Some(Value::Null) => Ok(None),
                Some(value) => integer(value).map(Some),
            };
            let (start, stop, step) = (bound(start)?, bound(stop)?, bound(step)?);
            match value {
                Value::Array(items) => {
                    let taken = sliced(items.len(), start, stop, step)?;
                    let mut size = 1;
                    let mut given = Vec::new();
                    for at in taken {
                        add_size(&items[at], &mut size)?;
                        given.push(items[at].clone());
                    }
                    Ok(Cow::Owned(Value::Array(given)))
                }
                Value::String(text) => {
                    let chars = characters(text, work)?;
                    let taken = sliced(chars.len(), start, stop, step)?;
                    let given: String = taken.into_iter().map(|at| chars[at]).collect();
                    Ok(Cow::Owned(json!(given)))
                }
                _ => Err(("TypeError", "object cannot be sliced".into())),
            }
        }
    }
}

/// The place of index `n` in a sequence of `length`, counted from the end when negative.
fn position(n: i64, length: usize) -> Option<usize> {
    let at = if n < 0 {
        n.checked_add(length as i64)?
    } else {
        n
    };
    usize::try_from(at).ok().filter(|at| *at < length)
}

/// The places a slice takes, as CPython's `slice.indices` has them.
fn sliced(
    length: usize,
    start: Option<i64>,
    stop: Option<i64>,
    step: Option<i64>,
) -> Result<Vec<usize>, Failed> {
    let step = step.map_or(1, i128::from);
    if step == 0 {
        return Err(("ValueError", "slice step cannot be zero".into()));
    }
    let length = length as i128;
    let (low, high) = if step < 0 {
        (-1, length - 1)
    } else {
        (0, length)
    };
    let within = |bound: Option<i64>, unset: i128| {
        bound.map_or(unset, |bound| {
            let bound = i128::from(bound);
            let from_start = if bound < 0 { bound + length } else { bound };
            from_start.clamp(low, high)
        })
    };
    let (mut at, end) = if step < 0 {
        (within(start, high), within(stop, low))
    } else {
        (within(start, low), within(stop, high))
    };
    let mut taken = Vec::new();
    while (step > 0 && at < end) || (step < 0 && at > end) {
        taken.push(at as usize);
        at += step;
    }
    Ok(taken)
}
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}
fn iterated(argument: Option<&Value>, builtin: &str) -> Result<Vec<Value>, Failed> {
    let value = argument.ok_or_else(|| ("TypeError", format!("{builtin} expected an iterable")))?;
    items_of(value.clone())
}
fn builtin(n: &str, a: Vec<Value>, out: &mut Vec<String>) -> Result<Value, (&'static str, String)> {
    let one = a.first();
    match n{
"print"=>{out.push(a.iter().map(py_str).collect::<Vec<_>>().join(" "));Ok(Value::Null)},"range"=>{let vals=a.iter().map(|v|v.as_i64().ok_or(("TypeError","range arguments must be integers".into()))).collect::<Result<Vec<_>,_>>()?;let (start,end,step)=match vals.as_slice(){[e]=>(0,*e,1),[s,e]=>(*s,*e,1),[s,e,p]=>(*s,*e,*p),_=>return Err(("TypeError","range expected 1 to 3 arguments".into()))};if step==0{return Err(("ValueError","range() arg 3 must not be zero".into()))}let mut v=Vec::new();let mut x=start;while if step>0{x<end}else{x>end}{if v.len()>=10000{return Err(("ValueError","range is limited to 10,000 items".into()))}v.push(json!(x));let Some(next)=x.checked_add(step) else { break };x=next;}Ok(Value::Array(v))},
"len"=>{let n=one.ok_or(("TypeError","len expected 1 argument".into()))?;let length=match n{Value::Array(a)=>a.len(),Value::String(s)=>s.chars().count(),Value::Object(m)=>m.len(),_=>return Err(("TypeError","object has no len()".into()))};Ok(json!(length))},
"sum"=>{let xs=iterated(one,"sum")?;let xs=xs.into_iter().map(as_number).collect::<Vec<_>>();if xs.iter().all(Value::is_i64){return xs.iter().try_fold(0i64,|total,value|total.checked_add(value.as_i64()?)).map(|sum|json!(sum)).ok_or(("OverflowError","integer result out of range".into()));}let sum=xs.iter().try_fold(0.0,|s,v|Ok::<_,(&'static str,String)>(s+as_f64(v)?))?;Number::from_f64(sum).map(Value::Number).ok_or(("OverflowError","numeric result out of range".into()))},
"abs"=>{let x=one.ok_or(("TypeError","abs expected 1 argument".into()))?;match x.as_i64(){Some(i)=>i.checked_abs().map(|i|json!(i)).ok_or(("OverflowError","integer result out of range".into())),None=>float(as_f64(x)?.abs())}},
"min"|"max"=>{let xs=if a.len()>1{a}else{iterated(one,n)?};ensure_comparable_values(&xs)?;let mut xs=xs.into_iter();let mut best=xs.next().ok_or(("ValueError","min/max arg is an empty sequence".into()))?;let wanted=if n=="min"{std::cmp::Ordering::Less}else{std::cmp::Ordering::Greater};for x in xs{if ordered(&x,&best)?==wanted{best=x}}Ok(best)},
"sorted"=>{let xs=iterated(one,"sorted")?;ensure_comparable_values(&xs)?;merge_sorted(xs).map(Value::Array)},
"all"|"any"=>{let xs=iterated(one,n)?;Ok(json!(if n=="all"{xs.iter().all(truthy)}else{xs.iter().any(truthy)}))},
"round"=>round(one.ok_or(("TypeError","round expected a number".into()))?,a.get(1)),
"enumerate"=>{let xs=iterated(one,"enumerate")?;let start=a.get(1).and_then(Value::as_i64).unwrap_or(0);let values=xs.iter().enumerate().map(|(i,v)|{let index=i64::try_from(i).ok().and_then(|i|start.checked_add(i)).ok_or(("OverflowError","enumerate index out of range".into()))?;Ok::<_,(&'static str,String)>(json!([index,v]))}).collect::<Result<Vec<_>,_>>()?;Ok(Value::Array(values))},
"zip"=>{let arrays=a.into_iter().map(items_of).collect::<Result<Vec<_>,_>>()?;let n=arrays.iter().map(Vec::len).min().unwrap_or(0);let mut arrays=arrays.into_iter().map(Vec::into_iter).collect::<Vec<_>>();Ok(Value::Array((0..n).map(|_|Value::Array(arrays.iter_mut().filter_map(Iterator::next).collect())).collect()))},
_=>Err(("ValueError","Calls are limited to safe builtins: abs, all, any, enumerate, len, max, min, print, range, round, sorted, sum, zip".into()))}
}
fn incomparable() -> Failed {
    (
        "TypeError",
        "min, max, and sorted require values of a single comparable type".into(),
    )
}

/// The first look of `min`, `max` and `sorted`: numbers, strings or lists. Whether two lists compare shows only when
/// they are compared ([`ordered`]).
fn ensure_comparable_values(values: &[Value]) -> Result<(), Failed> {
    let all_numbers = (values.iter()).all(|v| v.is_number() || v.is_boolean());
    let all_strings = values.iter().all(Value::is_string);
    let all_lists = values.iter().all(Value::is_array);
    if all_numbers || all_strings || all_lists {
        Ok(())
    } else {
        Err(incomparable())
    }
}

fn ordered(a: &Value, b: &Value) -> Result<std::cmp::Ordering, Failed> {
    compare_values(a, b).ok_or_else(incomparable)
}

/// A stable merge sort that ends at the first two values that do not compare. The standard library's sort has no way
/// to fail, and may panic when its comparison is not a total order.
fn merge_sorted(mut values: Vec<Value>) -> Result<Vec<Value>, Failed> {
    if values.len() < 2 {
        return Ok(values);
    }
    let right = values.split_off(values.len() / 2);
    let count = values.len() + right.len();
    let mut left = merge_sorted(values)?.into_iter().peekable();
    let mut right = merge_sorted(right)?.into_iter().peekable();
    let mut all = Vec::with_capacity(count);
    while let (Some(a), Some(b)) = (left.peek(), right.peek()) {
        let from = match ordered(b, a)? {
            std::cmp::Ordering::Less => &mut right,
            _ => &mut left,
        };
        all.extend(from.next());
    }
    all.extend(left);
    all.extend(right);
    Ok(all)
}

/// The number a value is compared as: `True` and `False` are 1 and 0.
fn compared(value: &Value) -> Option<Cow<'_, Value>> {
    match value {
        Value::Bool(truth) => Some(Cow::Owned(json!(u8::from(*truth)))),
        Value::Number(_) => Some(Cow::Borrowed(value)),
        _ => None,
    }
}

fn compare_values(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    if let (Some(a), Some(b)) = (a.as_str(), b.as_str()) {
        return Some(a.cmp(b));
    }
    if let (Value::Array(a), Value::Array(b)) = (a, b) {
        let differ = a.iter().zip(b).find(|(a, b)| !equal(a, b));
        return match differ {
            Some((a, b)) => compare_values(a, b),
            None => Some(a.len().cmp(&b.len())),
        };
    }
    let (a, b) = (compared(a)?, compared(b)?);
    let (Value::Number(a), Value::Number(b)) = (a.as_ref(), b.as_ref()) else {
        return None;
    };
    use std::cmp::Ordering;
    match (a.as_i64(), a.as_u64(), b.as_i64(), b.as_u64()) {
        (Some(a), _, Some(b), _) => Some(a.cmp(&b)),
        (Some(a), _, None, Some(b)) => Some(if a < 0 {
            Ordering::Less
        } else {
            (a as u64).cmp(&b)
        }),
        (None, Some(a), Some(b), _) => Some(if b < 0 {
            Ordering::Greater
        } else {
            a.cmp(&(b as u64))
        }),
        (None, Some(a), None, Some(b)) => Some(a.cmp(&b)),
        _ => {
            let integer = |n: &Number| (n.as_i64().map(i128::from)).or(n.as_u64().map(i128::from));
            match (integer(a), integer(b)) {
                (Some(a), _) => Some(integer_to_float(a, b.as_f64()?)),
                (_, Some(b)) => Some(integer_to_float(b, a.as_f64()?).reverse()),
                _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
            }
        }
    }
}

/// Exactly, as Python compares them: making a float of a large integer would lose its last digits.
fn integer_to_float(integer: i128, float: f64) -> std::cmp::Ordering {
    let floor = float.floor();
    // the cast saturates, which keeps a float beyond every 64-bit integer beyond it
    (integer.cmp(&(floor as i128))).then(if float > floor {
        std::cmp::Ordering::Less
    } else {
        std::cmp::Ordering::Equal
    })
}

fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        _ => py_repr(v),
    }
}
fn py_repr(v: &Value) -> String {
    match v {
        Value::String(s) => string_repr(s),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| format!("{}: {}", py_repr(&key_value(k)), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Number(number) => number_repr(number),
    }
}

/// In single quotes, or in double quotes when only that needs no escape.
fn string_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\\' => out.push_str("\\\\"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_ascii_control() => out.push_str(&format!("\\x{:02x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// A float as Python writes it: always with a point or an exponent, and an exponent below 1e-4 and from 1e16.
fn number_repr(number: &Number) -> String {
    if let Some(integer) = number.as_i64() {
        return integer.to_string();
    }
    if let Some(integer) = number.as_u64() {
        return integer.to_string();
    }
    let Some(float) = number.as_f64() else {
        return number.to_string();
    };
    let scientific = format!("{float:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if float != 0.0 && !(-4..16).contains(&exponent) {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{mantissa}e{sign}{:02}", exponent.unsigned_abs());
    }
    let plain = float.to_string();
    if plain.contains('.') {
        plain
    } else {
        format!("{plain}.0")
    }
}

#[cfg(test)]
mod tests {
    use super::evaluate;

    const TOO_LARGE: &str = "Error: ValueError: Value size limit of 100,000 exceeded";
    const TOO_MANY_STEPS: &str = "Error: ValueError: Evaluation step limit of 5,000,000 exceeded";

    #[test]
    fn lists_that_do_not_compare_are_an_error_wherever_they_stand() {
        const INCOMPARABLE: &str =
            "Error: TypeError: min, max, and sorted require values of a single comparable type";
        let lists_with_an_empty_one = [
            ("[[1], [], ['a']]", "[]"),
            ("[['a'], [], [1]]", "[]"),
            ("[[2], [1], [], [], ['a'], [3]]", "[]"),
            ("[[[1]], [[]], [['a']]]", "[[]]"),
        ];
        for (lists, least) in lists_with_an_empty_one {
            for builtin in ["sorted", "max"] {
                assert_eq!(evaluate(&format!("{builtin}({lists})")), INCOMPARABLE);
            }
            // As in Python: the empty list is the least, so `min` never compares a number with a string.
            assert_eq!(evaluate(&format!("min({lists})")), least, "{lists}");
        }
        for lists in [
            "[[1], [2], ['a']]",
            "[['a'], [2], [1]]",
            "[[2], [1], ['a'], [3]]",
            "[[[1]], [[2]], [['a']]]",
        ] {
            for builtin in ["sorted", "max", "min"] {
                assert_eq!(evaluate(&format!("{builtin}({lists})")), INCOMPARABLE);
            }
        }
        assert_eq!(
            evaluate("sorted([[2], [], [1, 0], [1]])"),
            "[[], [1], [1, 0], [2]]"
        );
        assert_eq!(
            evaluate("sorted([1, True, 0.5, 1.0])"),
            "[0.5, 1, True, 1.0]"
        );
        assert_eq!(evaluate("max([1, 1.0])"), "1");
        assert_eq!(evaluate("min(1.0, 1)"), "1.0");
    }

    #[test]
    fn many_large_arguments_are_counted_before_anything_is_made_of_them() {
        let many = ["a"; 400].join(", ");
        for expression in [
            format!("zip({many})"),
            format!("max({many})"),
            format!("[{many}]"),
        ] {
            assert_eq!(
                evaluate(&format!("a = range(10000)\n{expression}")),
                TOO_LARGE
            );
        }
        assert_eq!(evaluate("zip([1, 2, 3], 'ab')"), "[[1, 'a'], [2, 'b']]");
    }

    #[test]
    fn evaluates_safe_math() {
        assert_eq!(evaluate("sum([1, 2, 3, 4, 5])"), "15");
    }

    #[test]
    fn numeric_comparisons_and_negative_floor_division_match_python_semantics() {
        assert_eq!(evaluate("10 < 2"), "False");
        assert_eq!(evaluate("10 > 2"), "True");
        assert_eq!(evaluate("-7 // 3"), "-3");
        assert_eq!(evaluate("7 // -3"), "-3");
        assert_eq!(evaluate("-7 // -3"), "2");
        assert_eq!(evaluate("-7 % 3"), "2");
        assert_eq!(evaluate("7 % -3"), "-2");
        assert_eq!(evaluate("-7 % -3"), "-1");
        assert_eq!(
            evaluate("9223372036854775807 > 9223372036854775806"),
            "True"
        );
    }

    #[test]
    fn evaluates_comprehensions_and_print() {
        assert_eq!(
            evaluate("x = [i**2 for i in range(4)]\nprint('squares:', x)"),
            "squares: [0, 1, 4, 9]"
        );
    }

    #[test]
    fn blocks_unsupported_calls() {
        assert!(evaluate("__import__('os')").starts_with("Error: ValueError:"));
    }

    #[test]
    fn range_stops_cleanly_at_integer_boundaries() {
        assert_eq!(
            evaluate("range(9223372036854775806, 9223372036854775807, 2)"),
            "[9223372036854775806]"
        );
    }

    #[test]
    fn min_max_and_sorted_compare_strings_and_reject_mixed_types() {
        assert_eq!(evaluate("sorted(['z', 'a', 'm'])"), "['a', 'm', 'z']");
        assert_eq!(evaluate("min(['z', 'a', 'm'])"), "'a'");
        assert!(evaluate("sorted([1, 'a'])").starts_with("Error: TypeError:"));
    }

    #[test]
    fn enumerate_rejects_index_overflow() {
        assert_eq!(
            evaluate("enumerate(['a', 'b'], 9223372036854775807)"),
            "Error: OverflowError: enumerate index out of range"
        );
    }

    #[test]
    fn integer_division_and_remainder_boundaries_do_not_panic() {
        assert_eq!(
            evaluate("(-9223372036854775807 - 1) // -1"),
            "Error: OverflowError: integer division out of range"
        );
        assert_eq!(evaluate("(-9223372036854775807 - 1) % -1"), "0");
    }

    /// The expected texts are what CPython 3.15 gave for the same statements (an error by its type alone), made
    /// once, so that the test needs no Python.
    #[test]
    fn a_broad_table_of_expressions_gives_what_python_gives() {
        let mut wrong = Vec::new();
        for (code, expected) in [
            ("1 + 2 * 3", "7"),
            ("(1 + 2) * 3", "9"),
            ("7 / 2", "3.5"),
            ("8 / 2", "4.0"),
            ("7 // 2", "3"),
            ("-7 // 2", "-4"),
            ("7 % -3", "-2"),
            ("7.5 // -2", "-4.0"),
            ("2 ** 10", "1024"),
            ("-2 ** 2", "-4"),
            ("2 ** -2", "0.25"),
            ("1.5 + 2", "3.5"),
            ("0.1 + 0.2", "0.30000000000000004"),
            ("1.0 * 3", "3.0"),
            ("100000.0 * 100000.0", "10000000000.0"),
            ("10.0 ** 16", "1e+16"),
            ("10.0 ** 15", "1000000000000000.0"),
            ("1.0 / 100000", "1e-05"),
            ("1.0 / 1000", "0.001"),
            ("-0.0", "-0.0"),
            ("True + True", "2"),
            ("-True", "-1"),
            ("+False", "0"),
            ("True * 5", "5"),
            ("True == 1", "True"),
            ("[True, False] == [1, 0]", "True"),
            ("sum([True, True, False])", "2"),
            ("max([True, 0.5])", "True"),
            ("1 == 1.0", "True"),
            ("1 != 2", "True"),
            ("2 == 2 == 2", "True"),
            ("2 == 2 == 3", "False"),
            ("1 < 2 < 3", "True"),
            ("1 < 3 < 2", "False"),
            ("3 > 2 > 1", "True"),
            ("1 < 2 == 2", "True"),
            ("1 < 2 > 0", "True"),
            ("1 <= 1 <= 1 < 2", "True"),
            ("2 < 1 < 1 // 0", "False"),
            ("1 < 2 < 1 // 0", "Error: ZeroDivisionError:"),
            ("x = 5\n0 < x < 10", "True"),
            ("x = [1, 2]\n1 in x == True", "False"),
            ("2 in [1, 2] in [[1, 2]]", "True"),
            ("1 not in [2, 3]", "True"),
            ("2 not in [2]", "False"),
            ("'a' not in 'abc'", "False"),
            ("not 1 == 2", "True"),
            ("not 1 < 2 < 3", "False"),
            ("1 < 2 and 3 < 4", "True"),
            ("1 > 2 or 3 and 4", "4"),
            ("'a' < 'b' < 'c'", "True"),
            ("[1, 2] < [1, 3]", "True"),
            ("[1, 2] < [1, 2, 0]", "True"),
            ("[2] > [1, 9]", "True"),
            ("'abc'", "'abc'"),
            ("\"abc\"", "'abc'"),
            ("'it\\'s'", "\"it's\""),
            ("\"say \\\"hi\\\"\"", "'say \"hi\"'"),
            ("'both \\' and \\\"'", "'both \\' and \"'"),
            ("'C:\\\\' + 'k=v'", "'C:\\\\k=v'"),
            ("'a\\\\' == 'a\\\\'", "True"),
            ("x = 'C:\\\\'\nx + 'y=z'", "'C:\\\\y=z'"),
            ("x = 'a=b'\nx", "'a=b'"),
            ("x = \"q\\\"=1\"\nx", "'q\"=1'"),
            ("'tab\\there'", "'tab\\there'"),
            ("'line\\nbreak'", "'line\\nbreak'"),
            ("'ab' + 'cd'", "'abcd'"),
            ("'ab' * 3", "'ababab'"),
            ("3 * 'ab'", "'ababab'"),
            ("[0] * 3", "[0, 0, 0]"),
            ("'ab' * -1", "''"),
            ("'hello'[0]", "'h'"),
            ("'hello'[-1]", "'o'"),
            ("'hello'[1:3]", "'el'"),
            ("'hello'[::-1]", "'olleh'"),
            ("'hello'[::2]", "'hlo'"),
            ("'hello'[10:20]", "''"),
            ("'hello'[-3:]", "'llo'"),
            ("'héllo'[1]", "'é'"),
            ("x = [0, 1, 2, 3, 4]\nx[1:3]", "[1, 2]"),
            ("x = [0, 1, 2, 3, 4]\nx[:2]", "[0, 1]"),
            ("x = [0, 1, 2, 3, 4]\nx[2:]", "[2, 3, 4]"),
            ("x = [0, 1, 2, 3, 4]\nx[:]", "[0, 1, 2, 3, 4]"),
            ("x = [0, 1, 2, 3, 4]\nx[::-2]", "[4, 2, 0]"),
            ("x = [0, 1, 2, 3, 4]\nx[-2:]", "[3, 4]"),
            ("x = [0, 1, 2, 3, 4]\nx[:-2]", "[0, 1, 2]"),
            ("x = [0, 1, 2, 3, 4]\nx[4:1:-1]", "[4, 3, 2]"),
            ("x = [0, 1, 2, 3, 4]\nx[-100:100]", "[0, 1, 2, 3, 4]"),
            ("x = [[1, 2], [3, 4]]\nx[1][0]", "3"),
            ("x = [[1, 2], [3, 4]]\nx[0][::-1]", "[2, 1]"),
            ("x = [[1, 2], [3, 4]]\nx[-1][-1]", "4"),
            ("[1, 2, 3][1]", "2"),
            ("(1 + 2) * [1][0]", "3"),
            ("x = 'word'\nx[1][0]", "'o'"),
            ("x = [1]\nx[1]", "Error: IndexError:"),
            ("x = 'a'\nx[5]", "Error: IndexError:"),
            ("x = [1]\nx[1:0:0]", "Error: ValueError:"),
            ("x = [1]\nx['0']", "Error: TypeError:"),
            ("x = 5\nx[0]", "Error: TypeError:"),
            ("x = 5\nx[0:1]", "Error: TypeError:"),
            ("y[0]", "Error: NameError:"),
            ("{}", "{}"),
            ("{'a': 1, 'b': 2}", "{'a': 1, 'b': 2}"),
            ("{'b': 2, 'a': 1}", "{'b': 2, 'a': 1}"),
            ("{'a': 1,}", "{'a': 1}"),
            ("[1, 2,]", "[1, 2]"),
            ("{1: 'x', 2: 'y'}", "{1: 'x', 2: 'y'}"),
            ("{1: 'x'}[1]", "'x'"),
            ("{'a': 1}['a']", "1"),
            ("{'a': {'b': [1, 2]}}['a']['b'][1]", "2"),
            ("{\"it's\": 1}", "{\"it's\": 1}"),
            ("\"it's\" in {\"it's\": 1}", "True"),
            ("{\"'a'\": 1}", "{\"'a'\": 1}"),
            ("{'a\\\\b': 1}", "{'a\\\\b': 1}"),
            ("'a\\\\b' in {'a\\\\b': 1}", "True"),
            ("1 in {1: 2}", "True"),
            ("'1' in {1: 2}", "False"),
            ("True in {1: 2}", "True"),
            ("1.0 in {1: 2}", "True"),
            ("{1: 'a', True: 'b'}", "{1: 'b'}"),
            ("{1: 'a', 1.0: 'b'}", "{1: 'b'}"),
            ("{None: 1}[None]", "1"),
            ("{1.5: 2}", "{1.5: 2}"),
            ("{-1: 2}[-1]", "2"),
            ("{'a': 1} == {'a': 1.0}", "True"),
            ("{1: 2} == {1.0: 2}", "True"),
            ("{1: 2} == {'1': 2}", "False"),
            ("x = {'a': 1}\nx['b']", "Error: KeyError:"),
            ("x = {}\nx[1]", "Error: KeyError:"),
            ("{[1]: 2}", "Error: TypeError:"),
            ("len('abc')", "3"),
            ("len([1, 2])", "2"),
            ("len({'a': 1, 'b': 2})", "2"),
            ("len({})", "0"),
            ("len('')", "0"),
            ("len(5)", "Error: TypeError:"),
            ("len(None)", "Error: TypeError:"),
            ("len(1.5)", "Error: TypeError:"),
            ("[i for i in range(5)]", "[0, 1, 2, 3, 4]"),
            ("[i * i for i in range(5) if i % 2 == 0]", "[0, 4, 16]"),
            ("[i for i in range(10) if 2 < i < 6]", "[3, 4, 5]"),
            ("[c for c in 'abc']", "['a', 'b', 'c']"),
            ("[k for k in {'x': 1, 'y': 2}]", "['x', 'y']"),
            ("[k for k in {1: 2, 3: 4}]", "[1, 3]"),
            (
                "[[j for j in range(i)] for i in range(4)]",
                "[[], [0], [0, 1], [0, 1, 2]]",
            ),
            ("[x[0] for x in [[1], [2]]]", "[1, 2]"),
            ("[s[::-1] for s in ['ab', 'cd']]", "['ba', 'dc']"),
            ("x = 10\n[x for x in range(3)]\nx", "10"),
            ("[i for i in 5]", "Error: TypeError:"),
            ("sorted([3, 1, 2])", "[1, 2, 3]"),
            ("sorted('cab')", "['a', 'b', 'c']"),
            ("sorted({'b': 1, 'a': 2})", "['a', 'b']"),
            ("sorted([[2], [1, 5], [1]])", "[[1], [1, 5], [2]]"),
            ("sorted([1, 'a'])", "Error: TypeError:"),
            ("min([3, 1, 2])", "1"),
            ("max([3, 1, 2])", "3"),
            ("min(3, 1, 2)", "1"),
            ("max('abc')", "'c'"),
            ("max('a', 'b')", "'b'"),
            ("min([])", "Error: ValueError:"),
            ("sum([])", "0"),
            ("sum([1, 2.5])", "3.5"),
            ("sum('ab')", "Error: TypeError:"),
            ("sum(5)", "Error: TypeError:"),
            ("all([])", "True"),
            ("any([])", "False"),
            ("all([1, 'a'])", "True"),
            ("any([0, ''])", "False"),
            ("any('a')", "True"),
            ("abs(-3)", "3"),
            ("abs(-2.5)", "2.5"),
            ("abs('a')", "Error: TypeError:"),
            ("round(2.5)", "2"),
            ("round(3.14159, 3)", "3.142"),
            ("round(1234.5678, -2)", "1200.0"),
            ("range(1.5)", "Error: TypeError:"),
            ("[i for i in range(2, 10, 3)]", "[2, 5, 8]"),
            ("[i for i in range(5, 0, -1)]", "[5, 4, 3, 2, 1]"),
            ("sum([i for i in range(9)][1:4])", "6"),
            (
                "print('a', 1, [1, 'b'], None, True, 2.0)",
                "a 1 [1, 'b'] None True 2.0",
            ),
            ("print({'a': \"b'c\"})", "{'a': \"b'c\"}"),
            ("print()\n1", "1"),
            ("x = 1\ny = 2\nprint(x + y)\nx * y", "3\n=> 2"),
            ("None", "(evaluated with no output)"),
            ("1 + 'a'", "Error: TypeError:"),
            ("'a' - 'b'", "Error: TypeError:"),
            ("[1] + 2", "Error: TypeError:"),
            ("undefined", "Error: NameError:"),
            ("1 // 0", "Error: ZeroDivisionError:"),
            ("1.0 / 0", "Error: ZeroDivisionError:"),
            ("1 % 0", "Error: ZeroDivisionError:"),
            ("-'a'", "Error: TypeError:"),
            ("'a' < 1", "Error: TypeError:"),
            ("5 in 5", "Error: TypeError:"),
            ("1 in 'a'", "Error: TypeError:"),
            ("'unterminated", "Error: SyntaxError:"),
            ("1 +", "Error: SyntaxError:"),
            (")", "Error: SyntaxError:"),
            ("x = [1, 2]\ny = x + [3]\nprint(x, y)", "[1, 2] [1, 2, 3]"),
            ("x = 'ab'\nfor_ = x * 2\nfor_", "'abab'"),
            ("'=' + \"=\"", "'=='"),
            ("x = '=='\nx == '=='", "True"),
            ("'[(' + '{'", "'[({'"),
            ("'a\\'=b'", "\"a'=b\""),
            ("'#' + 'x'", "'#x'"),
        ] {
            let said = evaluate(code);
            let said = match said.match_indices(':').nth(1) {
                Some((end, _)) if said.starts_with("Error: ") => &said[..=end],
                _ => &said,
            };
            if said != expected {
                wrong.push(format!("{code:?}: {said:?}, Python: {expected:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn indexing_a_large_variable_copies_only_what_is_given() {
        // Copying `x` for every `x[0]` would be 9 * 10^12 units of work and hours of time.
        let code = "a = range(10000)\nx = a + a + a + a + a + a + a + a + a\nlen([[x[0] for j in a] for i in a])";
        let started = std::time::Instant::now();
        assert_eq!(evaluate(code), TOO_LARGE);
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
    }

    /// The limit of 100 holds across comprehensions, and what it allows fits the 2 MiB stack of the thread a
    /// call runs on, in a debug build too.
    #[test]
    fn nesting_is_limited_across_comprehensions_and_fits_a_small_stack() {
        const TOO_DEEP: &str = "Error: ValueError: Expression nesting limit exceeded";
        let nested = |open: &str, inner: &str, close: &str, n: usize| {
            format!("x = [1]\nlen({}{inner}{})", open.repeat(n), close.repeat(n))
        };
        let run = std::thread::Builder::new().stack_size(2 << 20);
        let run = run.spawn(move || {
            let comprehension = |n| evaluate(&nested("[", "1", " for a in x]", n));
            assert_eq!(comprehension(120), TOO_DEEP);
            assert_eq!(comprehension(98), "1");
            assert_eq!(evaluate(&nested("[", "1", "]", 98)), "1");
            assert_eq!(evaluate(&nested("sorted([", "1", "])", 49)), "1");
            assert_eq!(evaluate(&nested("(", "[1]", ")", 97)), "1");
            // Values that hold each other deeper and deeper are stopped before walking them needs a deep stack.
            let deeper = format!("x = {}x{}\n", "[".repeat(50), "]".repeat(50));
            let code = format!("x = 1\n{}x == x", deeper.repeat(100));
            assert_eq!(
                evaluate(&code),
                "Error: ValueError: Value nesting limit exceeded"
            );
        });
        run.unwrap().join().unwrap();
    }

    #[test]
    fn a_value_that_doubles_is_stopped_at_the_size_limit() {
        for start in ["x = 'ab'\n", "x = [1, 2]\n"] {
            let code = format!("{start}{}len(x)", "x = x + x\n".repeat(30));
            assert_eq!(evaluate(&code), TOO_LARGE, "{start}");
        }
        // nested, so that the length stays 2 while the size doubles
        let code = format!("x = [1]\n{}len(x)", "x = [x, x]\n".repeat(30));
        assert_eq!(evaluate(&code), TOO_LARGE);
    }

    #[test]
    fn nested_comprehensions_are_stopped_at_the_step_limit() {
        let code = "a = range(10000)\nlen([[[0 for k in a if k < 0] for j in a] for i in a])";
        assert_eq!(evaluate(code), TOO_MANY_STEPS);
    }

    #[test]
    fn copies_kept_in_variables_count_against_the_step_limit() {
        let copies: String = (0..800).map(|i| format!("v{i} = x\n")).collect();
        assert_eq!(
            evaluate(&format!("x = range(10000)\n{copies}1")),
            TOO_MANY_STEPS
        );
    }

    #[test]
    fn a_long_comprehension_within_the_limits_is_evaluated() {
        assert_eq!(evaluate("len([i * i for i in range(10000)])"), "10000");
    }

    /// The expected texts are what CPython prints for the same expression.
    #[test]
    fn operators_and_builtins_give_what_python_gives() {
        for (code, expected) in [
            ("10 / 2 == 5", "True"),
            ("5 in [10 / 2]", "True"),
            ("[1, 2] == [1.0, 2.0]", "True"),
            ("True == 1", "True"),
            ("1 != 1.0", "False"),
            ("2**53 + 1 == 9007199254740992.0", "False"),
            ("-7.5 % 2", "0.5"),
            ("7.5 % -2", "-0.5"),
            ("-7.5 // 2", "-4.0"),
            ("1 // 0.1", "9.0"),
            ("1 % 0.1", "0.09999999999999995"),
            ("0 or 5", "5"),
            ("'' or 'a'", "'a'"),
            ("3 and 4", "4"),
            ("0 and 4", "0"),
            ("[] or {}", "{}"),
            ("False and missing", "False"),
            ("True or 1 // 0", "True"),
            ("0 != 0 and 10 // 0 > 1", "False"),
            ("True or [y for y in missing]", "True"),
            ("abs(-3)", "3"),
            ("abs(-3.5)", "3.5"),
            ("round(3.7)", "4"),
            ("round(2.5)", "2"),
            ("round(-2.5)", "-2"),
            ("round(3.14159, 2)", "3.14"),
            ("round(2.675, 2)", "2.67"),
            ("round(1250, -2)", "1200"),
            ("round(1350, -2)", "1400"),
            ("round(7)", "7"),
            ("-2 ** 2", "-4"),
            ("(-2) ** 2", "4"),
            ("2 ** -1", "0.5"),
            ("1 ** 1000", "1"),
            ("(-1) ** 101", "-1"),
            ("2 ** 62", "4611686018427387904"),
            ("-9223372036854775808", "-9223372036854775808"),
            ("'a' in {'a': 1}", "True"),
            ("'b' in {'a': 1}", "False"),
            ("'ell' in 'hello'", "True"),
            ("sum([1, 2.5])", "3.5"),
        ] {
            assert_eq!(evaluate(code), expected, "{code}");
        }
        // a side that is not needed is not run
        assert_eq!(evaluate("x = True or print('no')\nx"), "True");
    }

    /// Python's integers grow; these are 64-bit, so what does not fit is an error, never a float.
    #[test]
    fn integers_that_do_not_fit_are_errors() {
        for code in [
            "9223372036854775807 + 1",
            "-9223372036854775807 - 2",
            "4611686018427387904 * 2",
            "2 ** 63",
            "2 ** 100",
            "9223372036854775808",
            "-(-9223372036854775807 - 1)",
            "abs(-9223372036854775807 - 1)",
            "sum([9223372036854775807, 1])",
            "round(9223372036854775807, -1)",
            "round(10.0 ** 19)",
        ] {
            let said = evaluate(code);
            assert!(said.starts_with("Error: OverflowError:"), "{code}: {said}");
        }
    }

    #[test]
    fn exponent_bound_check_handles_minimum_integer() {
        assert_eq!(
            evaluate("2 ** -9223372036854775808"),
            "Error: ValueError: Exponent must be an integer literal between -1000 and 1000"
        );
    }
}
