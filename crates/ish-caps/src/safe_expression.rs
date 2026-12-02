use serde_json::{json, Number, Value};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Number(String),
    String(String),
    Ident(String),
    Op(String),
    End,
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
            let mut parser = Parser::new(rhs, &mut env, &mut output)?;
            last = parser.parse_expression(0)?;
            parser.expect_end()?;
            env.insert(name.to_string(), last.clone());
            last = Value::Null;
        } else {
            let mut parser = Parser::new(line, &mut env, &mut output)?;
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
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == q {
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

fn assignment(line: &str) -> Option<(&str, &str)> {
    let mut quote = None;
    let mut depth = 0i32;
    let bytes = line.as_bytes();
    for i in 0..bytes.len() {
        let c = bytes[i] as char;
        if let Some(q) = quote {
            if c == q && (i == 0 || bytes[i - 1] != b'\\') {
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

struct Parser<'a> {
    tokens: Vec<Token>,
    index: usize,
    env: &'a mut BTreeMap<String, Value>,
    output: &'a mut Vec<String>,
    depth: usize,
}
impl<'a> Parser<'a> {
    fn new(
        s: &str,
        env: &'a mut BTreeMap<String, Value>,
        output: &'a mut Vec<String>,
    ) -> Result<Self, (&'static str, String)> {
        Ok(Self {
            tokens: tokenize(s)?,
            index: 0,
            env,
            output,
            depth: 0,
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
    fn parse_expression(&mut self, min: u8) -> Result<Value, (&'static str, String)> {
        self.depth += 1;
        if self.depth > 100 {
            return Err(("ValueError", "Expression nesting limit exceeded".into()));
        }
        let mut left = self.prefix()?;
        while let Some((prec, op, right_assoc)) = self.binary_op() {
            if prec < min {
                break;
            }
            self.pop();
            let right = self.parse_expression(if right_assoc { prec } else { prec + 1 })?;
            left = apply(op, left, right)?;
        }
        self.depth -= 1;
        Ok(left)
    }
    fn binary_op(&self) -> Option<(u8, &'static str, bool)> {
        match self.peek() {
            Token::Op(s) => Some(match s.as_str() {
                "or" => (1, "or", false),
                "and" => (2, "and", false),
                "==" => (3, "==", false),
                "!=" => (3, "!=", false),
                "<" => (3, "<", false),
                "<=" => (3, "<=", false),
                ">" => (3, ">", false),
                ">=" => (3, ">=", false),
                "in" => (3, "in", false),
                "+" => (4, "+", false),
                "-" => (4, "-", false),
                "*" => (5, "*", false),
                "/" => (5, "/", false),
                "//" => (5, "//", false),
                "%" => (5, "%", false),
                "**" => (6, "**", true),
                _ => return None,
            }),
            _ => None,
        }
    }
    fn prefix(&mut self) -> Result<Value, (&'static str, String)> {
        if self.eat("-") {
            return number_unary(self.prefix()?, true);
        }
        if self.eat("+") {
            return number_unary(self.prefix()?, false);
        }
        if self.eat("not") {
            return Ok(Value::Bool(!truthy(&self.parse_expression(3)?)));
        }
        match self.pop() {
            Token::Number(s) => parse_number(&s),
            Token::String(s) => Ok(Value::String(s)),
            Token::Ident(s) => {
                if s == "True" {
                    return Ok(Value::Bool(true));
                }
                if s == "False" {
                    return Ok(Value::Bool(false));
                }
                if s == "None" {
                    return Ok(Value::Null);
                }
                if self.eat("(") {
                    return self.call(&s);
                }
                let mut value = self
                    .env
                    .get(&s)
                    .cloned()
                    .ok_or(("NameError", format!("name '{s}' is not defined")))?;
                loop {
                    if self.eat("[") {
                        let idx = self.parse_expression(0)?;
                        self.expect("]")?;
                        value = index(value, idx)?;
                    } else {
                        break;
                    }
                }
                Ok(value)
            }
            Token::Op(s) if s == "(" => {
                let v = self.parse_expression(0)?;
                self.expect(")")?;
                Ok(v)
            }
            Token::Op(s) if s == "[" => self.array(),
            Token::Op(s) if s == "{" => self.object(),
            _ => Err(("SyntaxError", "invalid syntax".into())),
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
            let items = iterable
                .as_array()
                .cloned()
                .ok_or(("TypeError", "comprehension source must be iterable".into()))?;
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
            for item in items {
                let prior = self.env.insert(var.clone(), item);
                let include = !has_filter
                    || truthy(&eval_tokens(filter_tokens.clone(), self.env, self.output)?);
                if include {
                    results.push(eval_tokens(
                        expression_tokens.clone(),
                        self.env,
                        self.output,
                    )?);
                }
                restore(self.env, &var, prior);
            }
            return Ok(Value::Array(results));
        }
        let first = self.parse_expression(0)?;
        let mut values = vec![first];
        while self.eat(",") {
            if self.eat("]") {
                return Ok(Value::Array(values));
            }
            values.push(self.parse_expression(0)?);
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
        let mut m = serde_json::Map::new();
        if self.eat("}") {
            return Ok(Value::Object(m));
        }
        loop {
            let k = self.parse_expression(0)?;
            self.expect(":")?;
            let v = self.parse_expression(0)?;
            m.insert(py_repr(&k).trim_matches('\'').to_string(), v);
            if self.eat("}") {
                break;
            }
            self.expect(",")?;
        }
        Ok(Value::Object(m))
    }
    fn call(&mut self, name: &str) -> Result<Value, (&'static str, String)> {
        let mut a = Vec::new();
        if !self.eat(")") {
            loop {
                a.push(self.parse_expression(0)?);
                if self.eat(")") {
                    break;
                }
                self.expect(",")?;
            }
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
fn eval_tokens(
    mut tokens: Vec<Token>,
    env: &mut BTreeMap<String, Value>,
    output: &mut Vec<String>,
) -> Result<Value, (&'static str, String)> {
    tokens.push(Token::End);
    let mut p = Parser {
        tokens,
        index: 0,
        env,
        output,
        depth: 0,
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
    } else if let Ok(f) = s.parse::<f64>() {
        Number::from_f64(f)
            .map(Value::Number)
            .ok_or(("ValueError", "non-finite number".into()))
    } else {
        Err(("SyntaxError", "invalid numeric literal".into()))
    }
}
fn number_unary(v: Value, neg: bool) -> Result<Value, (&'static str, String)> {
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
fn apply(op: &str, a: Value, b: Value) -> Result<Value, (&'static str, String)> {
    match op {
        "+" if a.is_string() && b.is_string() => Ok(json!(format!(
            "{}{}",
            a.as_str().unwrap(),
            b.as_str().unwrap()
        ))),
        "+" if a.is_array() && b.is_array() => {
            let mut x = a.as_array().unwrap().clone();
            x.extend(b.as_array().unwrap().clone());
            Ok(Value::Array(x))
        }
        "+" | "-" | "*" | "/" | "//" | "%" | "**" => {
            if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
                let integer = match op {
                    "+" => x.checked_add(y),
                    "-" => x.checked_sub(y),
                    "*" => x.checked_mul(y),
                    "//" if y != 0 => floor_div(x, y),
                    "%" if y != 0 && x == i64::MIN && y == -1 => Some(0),
                    "%" if y != 0 => python_mod(x, y),
                    "**" if (0..=63).contains(&y) => x.checked_pow(y as u32),
                    _ => None,
                };
                if let Some(integer) = integer {
                    return Ok(json!(integer));
                }
                if matches!(op, "//" | "%") && y == 0 {
                    return Err(("ZeroDivisionError", "division by zero".into()));
                }
                if matches!(op, "//" | "%") && integer.is_none() {
                    return Err(("OverflowError", "integer division out of range".into()));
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
            if (op == "/" || op == "//" || op == "%") && y == 0.0 {
                return Err(("ZeroDivisionError", "division by zero".into()));
            }
            let r = match op {
                "+" => x + y,
                "-" => x - y,
                "*" => x * y,
                "/" => x / y,
                "//" => (x / y).floor(),
                "%" => x % y,
                _ => x.powf(y),
            };
            Number::from_f64(r)
                .map(Value::Number)
                .ok_or(("OverflowError", "numeric result out of range".into()))
        }
        "==" => Ok(json!(a == b)),
        "!=" => Ok(json!(a != b)),
        "and" => Ok(json!(truthy(&a) && truthy(&b))),
        "or" => Ok(json!(truthy(&a) || truthy(&b))),
        "in" => Ok(json!(
            b.as_array().is_some_and(|x| x.contains(&a))
                || b.as_str()
                    .is_some_and(|x| a.as_str().is_some_and(|y| x.contains(y)))
        )),
        "<" | "<=" | ">" | ">=" => {
            let ordering = compare_values(&a, &b).ok_or((
                "TypeError",
                "comparison requires values of the same comparable type".into(),
            ))?;
            Ok(json!(match op {
                "<" => ordering.is_lt(),
                "<=" => ordering.is_le(),
                ">" => ordering.is_gt(),
                _ => ordering.is_ge(),
            }))
        }
        _ => Err(("ValueError", "unsupported operator".into())),
    }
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

fn index(v: Value, i: Value) -> Result<Value, (&'static str, String)> {
    let n = i
        .as_i64()
        .ok_or(("TypeError", "sequence index must be an integer".into()))?;
    if let Some(a) = v.as_array() {
        let ix = if n < 0 { a.len() as i64 + n } else { n };
        return a
            .get(ix as usize)
            .cloned()
            .ok_or(("IndexError", "list index out of range".into()));
    }
    if let Some(s) = v.as_str() {
        let chars = s.chars().collect::<Vec<_>>();
        let ix = if n < 0 { chars.len() as i64 + n } else { n };
        return chars
            .get(ix as usize)
            .map(|c| json!(c.to_string()))
            .ok_or(("IndexError", "string index out of range".into()));
    }
    Err(("TypeError", "object is not subscriptable".into()))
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
fn builtin(n: &str, a: Vec<Value>, out: &mut Vec<String>) -> Result<Value, (&'static str, String)> {
    let one = a.first();
    match n{
"print"=>{out.push(a.iter().map(py_str).collect::<Vec<_>>().join(" "));Ok(Value::Null)},"range"=>{let vals=a.iter().map(|v|v.as_i64().ok_or(("TypeError","range arguments must be integers".into()))).collect::<Result<Vec<_>,_>>()?;let (start,end,step)=match vals.as_slice(){[e]=>(0,*e,1),[s,e]=>(*s,*e,1),[s,e,p]=>(*s,*e,*p),_=>return Err(("TypeError","range expected 1 to 3 arguments".into()))};if step==0{return Err(("ValueError","range() arg 3 must not be zero".into()))}let mut v=Vec::new();let mut x=start;while if step>0{x<end}else{x>end}{if v.len()>=10000{return Err(("ValueError","range is limited to 10,000 items".into()))}v.push(json!(x));let Some(next)=x.checked_add(step) else { break };x=next;}Ok(Value::Array(v))},
"len"=>{let n=one.ok_or(("TypeError","len expected 1 argument".into()))?;Ok(json!(n.as_array().map_or_else(||n.as_str().map_or(0,|s|s.chars().count()),|a|a.len())))},
"sum"=>{let xs=one.and_then(Value::as_array).ok_or(("TypeError","sum expected an iterable".into()))?;if xs.iter().all(Value::is_i64){if let Some(sum)=xs.iter().try_fold(0i64,|total,value|total.checked_add(value.as_i64()?)){return Ok(json!(sum));}}let sum=xs.iter().try_fold(0.0,|s,v|Ok::<_,(&'static str,String)>(s+as_f64(v)?))?;Number::from_f64(sum).map(Value::Number).ok_or(("OverflowError","numeric result out of range".into()))},
"abs"=>Number::from_f64(as_f64(one.ok_or(("TypeError","abs expected 1 argument".into()))?)?.abs()).map(Value::Number).ok_or(("OverflowError","numeric result out of range".into())),
"min"|"max"=>{let xs=one.and_then(Value::as_array).ok_or(("TypeError","expected an iterable".into()))?;ensure_comparable_values(xs)?;let v=xs.iter().cloned().reduce(|a,b|{let cmp=compare_values(&a,&b).expect("validated comparable values");if (n=="min"&&cmp.is_le())||(n=="max"&&cmp.is_ge()){a}else{b}}).ok_or(("ValueError","min/max arg is an empty sequence".into()))?;Ok(v)},
"sorted"=>{let mut xs=one.and_then(Value::as_array).cloned().ok_or(("TypeError","sorted expected an iterable".into()))?;ensure_comparable_values(&xs)?;xs.sort_by(|a,b|compare_values(a,b).expect("validated comparable values"));Ok(Value::Array(xs))},
"all"|"any"=>{let xs=one.and_then(Value::as_array).ok_or(("TypeError","expected an iterable".into()))?;Ok(json!(if n=="all"{xs.iter().all(truthy)}else{xs.iter().any(truthy)}))},
"round"=>{let x=as_f64(one.ok_or(("TypeError","round expected a number".into()))?)?;let digits=a.get(1).and_then(Value::as_i64).unwrap_or(0).clamp(-12,12) as i32;let p=10f64.powi(digits);Number::from_f64((x*p).round()/p).map(Value::Number).ok_or(("OverflowError","numeric result out of range".into()))},
"enumerate"=>{let xs=one.and_then(Value::as_array).ok_or(("TypeError","enumerate expected an iterable".into()))?;let start=a.get(1).and_then(Value::as_i64).unwrap_or(0);let values=xs.iter().enumerate().map(|(i,v)|{let index=i64::try_from(i).ok().and_then(|i|start.checked_add(i)).ok_or(("OverflowError","enumerate index out of range".into()))?;Ok::<_,(&'static str,String)>(json!([index,v]))}).collect::<Result<Vec<_>,_>>()?;Ok(Value::Array(values))},
"zip"=>{let arrays=a.iter().map(|v|v.as_array().ok_or(("TypeError","zip arguments must be iterable".into()))).collect::<Result<Vec<_>,_>>()?;let n=arrays.iter().map(|x|x.len()).min().unwrap_or(0);Ok(Value::Array((0..n).map(|i|Value::Array(arrays.iter().map(|x|x[i].clone()).collect())).collect()))},
_=>Err(("ValueError","Calls are limited to safe builtins: abs, all, any, enumerate, len, max, min, print, range, round, sorted, sum, zip".into()))}
}
fn ensure_comparable_values(values: &[Value]) -> Result<(), (&'static str, String)> {
    let all_numbers = values.iter().all(Value::is_number);
    let all_strings = values.iter().all(Value::is_string);
    if values.is_empty() || all_numbers || all_strings {
        Ok(())
    } else {
        Err((
            "TypeError",
            "min, max, and sorted require values of a single comparable type".into(),
        ))
    }
}

fn compare_values(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    if let (Some(a), Some(b)) = (a.as_str(), b.as_str()) {
        return Some(a.cmp(b));
    }
    let (Value::Number(a), Value::Number(b)) = (a, b) else {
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
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        _ => py_repr(v),
    }
}
fn py_repr(v: &Value) -> String {
    match v {
        Value::String(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| format!("'{}': {}", k, py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Number(number) if number.as_i64().is_some() => number.as_i64().unwrap().to_string(),
        Value::Number(number) if number.as_u64().is_some() => number.as_u64().unwrap().to_string(),
        _ => v.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::evaluate;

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

    #[test]
    fn exponent_bound_check_handles_minimum_integer() {
        assert_eq!(
            evaluate("2 ** -9223372036854775808"),
            "Error: ValueError: Exponent must be an integer literal between -1000 and 1000"
        );
    }
}
