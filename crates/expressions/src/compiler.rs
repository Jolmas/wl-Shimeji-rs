//! Compilador de expresiones Shimeji-EE a bytecode `.wlshm`.
//!
//! Portaje directo de `src/shimejictl/{tokenizer,astnode,bytecode,compiler}.py`.
//! Se conservan las peculiaridades del original: `.lower()` global, `STORE` de
//! 9 bytes con marcadores y cálculo de saltos que contabiliza 10 bytes por
//! `STORE`.

use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulus,
    Power,
    BitwiseAnd,
    BitwiseOr,
    BitwiseXor,
    BitwiseNot,
    LeftShift,
    RightShift,
    Or,
    And,
    Not,
    Increment,
    Decrement,
    LessThan,
    LessThanOrEqual,
    GreaterThan,
    GreaterThanOrEqual,
    Equal,
    NotEqual,
    Invalid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenType {
    Identifier,
    Number,
    OpeningBracket,
    ClosingBracket,
    Operator,
    QuestionMark,
    Colon,
    Semicolon,
    Eof,
    AccessOperator,
    Comma,
    Invalid,
}

#[derive(Clone, Debug)]
pub struct Token {
    kind: TokenType,
    op: Option<Op>,
    value: String,
}

impl Token {
    fn eof() -> Self {
        Self {
            kind: TokenType::Eof,
            op: None,
            value: String::new(),
        }
    }
}

fn op_from_string(s: &str) -> Option<Op> {
    Some(match s {
        "+" => Op::Add,
        "-" => Op::Subtract,
        "*" => Op::Multiply,
        "/" => Op::Divide,
        "%" => Op::Modulus,
        "&" => Op::BitwiseAnd,
        "|" => Op::BitwiseOr,
        "^" => Op::BitwiseXor,
        "~" => Op::BitwiseNot,
        "<<" => Op::LeftShift,
        ">>" => Op::RightShift,
        "<" => Op::LessThan,
        "<=" => Op::LessThanOrEqual,
        ">" => Op::GreaterThan,
        ">=" => Op::GreaterThanOrEqual,
        "==" => Op::Equal,
        "!=" => Op::NotEqual,
        "**" => Op::Power,
        "!" => Op::Not,
        "||" => Op::Or,
        "&&" => Op::And,
        "++" => Op::Increment,
        "--" => Op::Decrement,
        _ => return None,
    })
}

/// Prepara la expresión como `__prepare_string` del tokenizer original.
pub fn prepare_string(input: &str) -> Result<String, String> {
    let mut s = input;
    if s.starts_with("${") || s.starts_with("#{") {
        if s.ends_with('}') {
            s = &s[2..s.len() - 1];
        } else {
            return Err("Invalid string interpolation".into());
        }
    }
    let s = s
        .to_lowercase()
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&copy;", "©")
        .replace("&reg;", "®")
        .replace("&trade;", "™")
        .replace("&euro;", "€")
        .replace("&pound;", "£")
        .replace("math.random*", "math.random()*")
        .replace("math.random/", "math.random()/")
        .replace("math.random-", "math.random()-")
        .replace("math.random+", "math.random()+");
    Ok(s)
}

fn is_identifier(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_number(c: char) -> bool {
    c.is_ascii_digit()
}

fn is_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

fn init_token(c: char) -> Option<Token> {
    let tok = |kind, value: String| Token {
        kind,
        op: None,
        value,
    };
    if is_identifier(c) {
        Some(tok(TokenType::Identifier, c.to_string()))
    } else if is_number(c) {
        Some(tok(TokenType::Number, c.to_string()))
    } else if "+-*/%&|^<>=!".contains(c) {
        let mut t = tok(TokenType::Operator, c.to_string());
        t.op = op_from_string(&t.value);
        Some(t)
    } else if "()[]{}".contains(c) {
        let kind = if "([{".contains(c) {
            TokenType::OpeningBracket
        } else {
            TokenType::ClosingBracket
        };
        Some(tok(kind, c.to_string()))
    } else if c == '.' {
        Some(tok(TokenType::AccessOperator, c.to_string()))
    } else if c == '?' {
        Some(tok(TokenType::QuestionMark, c.to_string()))
    } else if c == ':' {
        Some(tok(TokenType::Colon, c.to_string()))
    } else if c == ';' {
        Some(tok(TokenType::Semicolon, c.to_string()))
    } else if c == ',' {
        Some(tok(TokenType::Comma, c.to_string()))
    } else {
        None
    }
}

/// Tokenización equivalente a `Tokenizer.tokenize`.
pub fn tokenize(expression: &str) -> Result<Vec<Token>, String> {
    let string = prepare_string(expression)?;
    let mut tokens = Vec::new();
    let mut current: Option<Token> = None;
    for ch in string.chars() {
        match current.take() {
            None => {
                if !is_whitespace(ch) {
                    current = init_token(ch);
                    // Carácter no reconocido: el original descarta el token vacío.
                }
            }
            Some(mut t) => {
                if is_whitespace(ch) {
                    tokens.push(emit_token(t));
                } else {
                    match t.kind {
                        TokenType::Identifier => {
                            if is_identifier(ch) || is_number(ch) {
                                t.value.push(ch);
                                current = Some(t);
                            } else {
                                tokens.push(emit_token(t));
                                current = init_token(ch);
                            }
                        }
                        TokenType::Number => {
                            if is_number(ch) || ch == '.' {
                                t.value.push(ch);
                                current = Some(t);
                            } else if is_identifier(ch) {
                                t.kind = TokenType::Invalid;
                                tokens.push(t);
                            } else {
                                tokens.push(emit_token(t));
                                current = init_token(ch);
                            }
                        }
                        TokenType::Operator => {
                            let combined = format!("{}{}", t.value, ch);
                            if op_from_string(&combined).is_some() {
                                t.value = combined;
                                current = Some(t);
                            } else {
                                tokens.push(emit_token(t));
                                current = init_token(ch);
                            }
                        }
                        TokenType::OpeningBracket | TokenType::ClosingBracket => {
                            tokens.push(emit_token(t));
                            current = init_token(ch);
                        }
                        _ => {
                            tokens.push(emit_token(t));
                            current = init_token(ch);
                        }
                    }
                }
            }
        }
    }
    if let Some(t) = current {
        tokens.push(emit_token(t));
    }
    Ok(tokens)
}

fn emit_token(mut t: Token) -> Token {
    if t.kind == TokenType::Operator {
        match op_from_string(&t.value) {
            Some(op) => t.op = Some(op),
            None => {
                t.kind = TokenType::Invalid;
                t.op = Some(Op::Invalid);
            }
        }
    }
    t
}

#[derive(Clone, Debug)]
enum Node {
    Literal(f32),
    Variable(String),
    Member(Box<Node>, String),
    Call(Box<Node>, Vec<Node>),
    Unary(Op, Box<Node>),
    Binary(Box<Node>, Op, Box<Node>),
    Ternary(Box<Node>, Box<Node>, Box<Node>),
}

impl Node {
    /// Equivalente a `str(node)` para `FunctionCallNode`: solo losMemberAccess
    /// tienen `__str__` propio; los demás usan `__repr__`.
    fn as_name(&self) -> String {
        match self {
            Node::Member(left, right) => format!("{}.{}", left.as_name(), right),
            Node::Variable(name) => name.clone(),
            Node::Literal(v) => v.to_string(),
            _ => String::new(),
        }
    }
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn current(&self) -> Token {
        self.tokens
            .get(self.pos)
            .cloned()
            .unwrap_or_else(Token::eof)
    }

    fn eat(&mut self, kind: TokenType) -> Result<Token, String> {
        let current = self.current();
        if current.kind == kind {
            self.pos += 1;
            Ok(current)
        } else {
            Err(format!(
                "Expected token {kind:?}, but got {:?}",
                current.kind
            ))
        }
    }

    fn parse(&mut self) -> Result<Node, String> {
        self.parse_expression()
    }

    fn parse_expression(&mut self) -> Result<Node, String> {
        self.parse_ternary()
    }

    fn parse_ternary(&mut self) -> Result<Node, String> {
        let condition = self.parse_logical_or()?;
        if self.current().kind == TokenType::QuestionMark {
            self.eat(TokenType::QuestionMark)?;
            let true_expr = self.parse_expression()?;
            self.eat(TokenType::Colon)?;
            let false_expr = self.parse_expression()?;
            Ok(Node::Ternary(
                Box::new(condition),
                Box::new(true_expr),
                Box::new(false_expr),
            ))
        } else {
            Ok(condition)
        }
    }

    fn binary_level(
        &mut self,
        ops: &[Op],
        next: fn(&mut Parser) -> Result<Node, String>,
    ) -> Result<Node, String> {
        let mut node = next(self)?;
        while self.current().op.map(|o| ops.contains(&o)).unwrap_or(false) {
            let op = self.eat(TokenType::Operator)?.op.unwrap();
            let right = next(self)?;
            node = Node::Binary(Box::new(node), op, Box::new(right));
        }
        Ok(node)
    }

    fn parse_logical_or(&mut self) -> Result<Node, String> {
        self.binary_level(&[Op::Or], Parser::parse_logical_and)
    }

    fn parse_logical_and(&mut self) -> Result<Node, String> {
        self.binary_level(&[Op::And], Parser::parse_equality)
    }

    fn parse_equality(&mut self) -> Result<Node, String> {
        self.binary_level(&[Op::Equal, Op::NotEqual], Parser::parse_comparison)
    }

    fn parse_comparison(&mut self) -> Result<Node, String> {
        self.binary_level(
            &[
                Op::LessThan,
                Op::LessThanOrEqual,
                Op::GreaterThan,
                Op::GreaterThanOrEqual,
            ],
            Parser::parse_additive,
        )
    }

    fn parse_additive(&mut self) -> Result<Node, String> {
        self.binary_level(&[Op::Add, Op::Subtract], Parser::parse_multiplicative)
    }

    fn parse_multiplicative(&mut self) -> Result<Node, String> {
        self.binary_level(
            &[Op::Multiply, Op::Divide, Op::Modulus],
            Parser::parse_unary,
        )
    }

    fn parse_unary(&mut self) -> Result<Node, String> {
        let token = self.current();
        if matches!(
            token.op,
            Some(Op::Not | Op::Subtract | Op::BitwiseNot | Op::Add)
        ) {
            let op = self.eat(TokenType::Operator)?.op.unwrap();
            let operand = self.parse_unary()?;
            Ok(Node::Unary(op, Box::new(operand)))
        } else {
            self.parse_primary()
        }
    }

    fn parse_primary(&mut self) -> Result<Node, String> {
        let token = self.current();
        match token.kind {
            TokenType::Number => {
                self.eat(TokenType::Number)?;
                Ok(Node::Literal(token.value.parse().unwrap_or(0.0)))
            }
            TokenType::Identifier => {
                let mut node = match token.value.as_str() {
                    "true" => {
                        self.eat(TokenType::Identifier)?;
                        Node::Literal(1.0)
                    }
                    "false" => {
                        self.eat(TokenType::Identifier)?;
                        Node::Literal(0.0)
                    }
                    _ => Node::Variable(self.eat(TokenType::Identifier)?.value),
                };
                while self.current().kind == TokenType::AccessOperator {
                    self.eat(TokenType::AccessOperator)?;
                    let right = self.eat(TokenType::Identifier)?.value;
                    node = Node::Member(Box::new(node), right);
                }
                if self.current().kind == TokenType::OpeningBracket {
                    self.eat(TokenType::OpeningBracket)?;
                    let mut arguments = Vec::new();
                    while self.current().kind != TokenType::ClosingBracket
                        && self.current().kind != TokenType::Eof
                    {
                        arguments.push(self.parse_expression()?);
                        if self.current().kind == TokenType::Comma {
                            self.eat(TokenType::Comma)?;
                        }
                    }
                    if self.current().kind == TokenType::ClosingBracket {
                        self.eat(TokenType::ClosingBracket)?;
                    } else {
                        return Err("Missing closing bracket for function call".into());
                    }
                    Ok(Node::Call(Box::new(node), arguments))
                } else {
                    Ok(node)
                }
            }
            TokenType::OpeningBracket => {
                self.eat(TokenType::OpeningBracket)?;
                let node = self.parse_expression()?;
                self.eat(TokenType::ClosingBracket)?;
                Ok(node)
            }
            _ => Err(format!("Unexpected token: {token:?}")),
        }
    }
}

const FORCED_EXTERNAL: &[&str] = &["mascot.anchor", "mascot.totalcount", "mascot.count"];

const FORCED_LOCAL: &[&str] = &[
    "name",
    "type",
    "class",
    "embedded",
    "move",
    "stay",
    "animate",
    "sequence",
    "select",
    "bordertype",
    "ceiling",
    "wall",
    "floor",
    "targetx",
    "targety",
    "velocityx",
    "velocityy",
    "velocityparam",
    "initialvx",
    "initialvy",
    "gravity",
    "registancex",
    "registancey",
    "lookright",
    "ieoffsetx",
    "ieoffsety",
    "x",
    "y",
    "bornx",
    "borny",
    "bornbehaviour",
    "bornmascot",
    "borninterval",
    "borntransient",
    "borncount",
    "transformbehaviour",
    "transformmascot",
    "affordance",
    "behaviour",
    "targetbehaviour",
    "loop",
    "animation",
    "condition",
    "image",
    "imageright",
    "imageanchor",
    "velocity",
    "duration",
    "draggable",
    "sound",
    "volume",
    "behaviourlist",
    "chasemouse",
    "frequency",
    "hidden",
    "nextbehaviourlist",
    "add",
    "behaviourreference",
    "fall",
    "dragged",
    "thrown",
    "footx",
    "footdx",
    "offsetx",
    "offsety",
    "pose",
    "hotspot",
    "shape",
    "origin",
    "size",
    "constant",
    "value",
    "isturn",
    "targetlook",
    "information",
    "previewimage",
    "splashimage",
    "artist",
    "scripter",
    "url",
    "commissioner",
    "support",
    "toggleable",
    "count",
    "lookright",
    "gap",
];

fn remap_symbol(name: &str) -> String {
    let lower = name.to_lowercase();
    if !FORCED_LOCAL.contains(&lower.as_str()) {
        return name.to_string();
    }
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => format!("mascot.{}{}", first.to_lowercase(), chars.as_str()),
        None => name.to_string(),
    }
}

#[allow(dead_code)] // `Bnz` es un opcode del original que el compilador aún no emite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpCode {
    Err,
    Ret,
    LoadL,
    LoadE,
    Store,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    And,
    Or,
    Xor,
    Not,
    LShift,
    RShift,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    Land,
    Lor,
    Lnot,
    Bqz,
    Bnz,
    Jmp,
    Call,
}

impl OpCode {
    fn hex(self) -> &'static str {
        match self {
            Self::Err => "00",
            Self::Ret => "01",
            Self::LoadL => "10",
            Self::LoadE => "11",
            Self::Store => "12",
            Self::Add => "20",
            Self::Sub => "21",
            Self::Mul => "22",
            Self::Div => "23",
            Self::Mod => "24",
            Self::Pow => "25",
            Self::And => "30",
            Self::Or => "31",
            Self::Xor => "32",
            Self::Not => "33",
            Self::LShift => "34",
            Self::RShift => "35",
            Self::Lt => "40",
            Self::Le => "41",
            Self::Gt => "42",
            Self::Ge => "43",
            Self::Eq => "44",
            Self::Ne => "45",
            Self::Land => "50",
            Self::Lor => "51",
            Self::Lnot => "52",
            Self::Bqz => "60",
            Self::Bnz => "61",
            Self::Jmp => "62",
            Self::Call => "70",
        }
    }
}

#[derive(Clone, Debug)]
enum Instr {
    Plain(OpCode),
    Imm(OpCode, u8),
    Store(f32),
    Branch(OpCode, usize),
}

impl Instr {
    fn op(&self) -> OpCode {
        match self {
            Self::Plain(op) | Self::Imm(op, _) | Self::Branch(op, _) => *op,
            Self::Store(_) => OpCode::Store,
        }
    }
}

/// Programa compilado; serializable a la representación `scripts.json`.
#[derive(Clone, Debug)]
pub struct Program {
    instructions: Vec<Instr>,
    pub local_vars: Vec<String>,
    pub global_vars: Vec<String>,
    pub functions: Vec<String>,
    pub evaluate_once: bool,
}

impl Program {
    pub fn from_expression(expression: &str) -> Self {
        let tokens = tokenize(expression).unwrap_or_default();
        let mut parser = Parser { tokens, pos: 0 };
        let root = match parser.parse() {
            Ok(node) => node,
            Err(err) => {
                eprintln!(
                    "WARNING: Unable to compile expression \"{expression}\": {err}!\nAssuming that expression always return 0"
                );
                Node::Literal(0.0)
            }
        };
        let mut program = Self {
            instructions: Vec::new(),
            local_vars: Vec::new(),
            global_vars: Vec::new(),
            functions: Vec::new(),
            evaluate_once: !expression.starts_with("#{"),
        };
        program.compile_node(&root);
        program.instructions.push(Instr::Plain(OpCode::Ret));
        program
    }

    fn intern(list: &mut Vec<String>, name: &str) -> usize {
        match list.iter().position(|n| n == name) {
            Some(index) => index,
            None => {
                list.push(name.to_string());
                list.len() - 1
            }
        }
    }

    fn compile_node(&mut self, node: &Node) {
        match node {
            Node::Literal(value) => self.instructions.push(Instr::Store(*value)),
            Node::Variable(name) => {
                let mut symbol = name.clone();
                if !FORCED_EXTERNAL.contains(&symbol.to_lowercase().as_str()) {
                    symbol = remap_symbol(&symbol);
                    let index = Self::intern(&mut self.local_vars, &symbol);
                    self.instructions
                        .push(Instr::Imm(OpCode::LoadL, index as u8));
                } else {
                    let index = Self::intern(&mut self.global_vars, &symbol);
                    self.instructions
                        .push(Instr::Imm(OpCode::LoadL, index as u8));
                }
            }
            Node::Member(left, right) => {
                let mut name = format!("{}.{}", left.as_name(), right);
                name = remap_symbol(&name);
                let dots = name.matches('.').count();
                if dots != 1
                    || (FORCED_EXTERNAL.contains(&name.to_lowercase().as_str())
                        && !FORCED_LOCAL.contains(&name.to_lowercase().as_str()))
                {
                    let index = Self::intern(&mut self.global_vars, &name);
                    self.instructions
                        .push(Instr::Imm(OpCode::LoadE, index as u8));
                } else {
                    if name.starts_with("mascot.")
                        || FORCED_LOCAL.contains(&name.to_lowercase().as_str())
                    {
                        let index = Self::intern(&mut self.local_vars, &name);
                        self.instructions
                            .push(Instr::Imm(OpCode::LoadL, index as u8));
                    }
                    if name.starts_with("math.")
                        || FORCED_EXTERNAL.contains(&name.to_lowercase().as_str())
                    {
                        let index = Self::intern(&mut self.global_vars, &name);
                        self.instructions
                            .push(Instr::Imm(OpCode::LoadE, index as u8));
                    }
                }
            }
            Node::Unary(op, operand) => match op {
                Op::Not => {
                    self.compile_node(operand);
                    self.instructions.push(Instr::Plain(OpCode::Lnot));
                }
                Op::Subtract => {
                    self.instructions.push(Instr::Store(0.0));
                    self.compile_node(operand);
                    self.instructions.push(Instr::Plain(OpCode::Sub));
                }
                Op::BitwiseNot => {
                    self.compile_node(operand);
                    self.instructions.push(Instr::Plain(OpCode::Not));
                }
                Op::Add => self.compile_node(operand),
                _ => {}
            },
            Node::Binary(left, op, right) => {
                self.compile_node(left);
                self.compile_node(right);
                let opcode = match op {
                    Op::Add => OpCode::Add,
                    Op::Subtract => OpCode::Sub,
                    Op::Multiply => OpCode::Mul,
                    Op::Divide => OpCode::Div,
                    Op::Modulus => OpCode::Mod,
                    Op::Power => OpCode::Pow,
                    Op::BitwiseAnd => OpCode::And,
                    Op::BitwiseOr => OpCode::Or,
                    Op::BitwiseXor => OpCode::Xor,
                    Op::LeftShift => OpCode::LShift,
                    Op::RightShift => OpCode::RShift,
                    Op::LessThan => OpCode::Lt,
                    Op::LessThanOrEqual => OpCode::Le,
                    Op::GreaterThan => OpCode::Gt,
                    Op::GreaterThanOrEqual => OpCode::Ge,
                    Op::Equal => OpCode::Eq,
                    Op::NotEqual => OpCode::Ne,
                    Op::And => OpCode::Land,
                    Op::Or => OpCode::Lor,
                    _ => OpCode::Err,
                };
                self.instructions.push(Instr::Plain(opcode));
            }
            Node::Ternary(condition, true_expr, false_expr) => {
                self.compile_node(condition);
                let branch = self.instructions.len();
                self.instructions.push(Instr::Branch(OpCode::Bqz, 0));
                self.compile_node(true_expr);
                let jump = self.instructions.len();
                self.instructions.push(Instr::Branch(OpCode::Jmp, 0));
                let offset = self.instructions.len() - branch;
                self.instructions[branch] = Instr::Branch(OpCode::Bqz, offset);
                self.compile_node(false_expr);
                let offset = self.instructions.len() - jump;
                self.instructions[jump] = Instr::Branch(OpCode::Jmp, offset);
            }
            Node::Call(function, arguments) => {
                let name = function.as_name();
                for argument in arguments {
                    self.compile_node(argument);
                }
                let index = Self::intern(&mut self.functions, &name);
                self.instructions
                    .push(Instr::Imm(OpCode::Call, index as u8));
            }
        }
    }

    /// Serialización exacta a la cadena hexadecimal de `scripts.json`.
    pub fn instructions_hex(&self) -> String {
        let mut out = String::new();
        for (index, instr) in self.instructions.iter().enumerate() {
            match instr {
                Instr::Imm(op, value) => {
                    out.push_str(op.hex());
                    out.push_str(&format!("{value:02X}"));
                }
                Instr::Store(value) => {
                    let bits = value.to_bits().to_le_bytes();
                    out.push_str(&format!(
                        "12{:02X}13{:02X}14{:02X}15{:02X}8000",
                        bits[0], bits[1], bits[2], bits[3]
                    ));
                }
                Instr::Branch(op, operand) => {
                    out.push_str(op.hex());
                    // El original cuenta 10 bytes por STORE en las ramas,
                    // que es exactamente lo que emite (opcode + 9 bytes).
                    let mut offset = 0usize;
                    for following in self.instructions.iter().skip(index + 1).take(*operand) {
                        offset += if following.op() == OpCode::Store {
                            10
                        } else {
                            2
                        };
                    }
                    out.push_str(&format!("{offset:02X}"));
                }
                Instr::Plain(op) => {
                    out.push_str(op.hex());
                    out.push_str("00");
                }
            }
        }
        out
    }

    /// Serialización binaria para la VM del demonio: `(opcode, operando)` por
    /// instrucción, con `STORE` expandido a cuatro pares como en el original.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (index, instr) in self.instructions.iter().enumerate() {
            match instr {
                Instr::Imm(op, value) => {
                    out.push(u8::from_str_radix(op.hex(), 16).unwrap());
                    out.push(*value);
                }
                Instr::Store(value) => {
                    let bits = value.to_bits().to_le_bytes();
                    for (i, byte) in bits.iter().enumerate() {
                        out.push(0x12 + i as u8);
                        out.push(*byte);
                    }
                }
                Instr::Branch(op, operand) => {
                    out.push(u8::from_str_radix(op.hex(), 16).unwrap());
                    let mut offset = 0usize;
                    for following in self.instructions.iter().skip(index + 1).take(*operand) {
                        offset += if following.op() == OpCode::Store {
                            10
                        } else {
                            2
                        };
                    }
                    out.push(offset as u8);
                }
                Instr::Plain(op) => {
                    out.push(u8::from_str_radix(op.hex(), 16).unwrap());
                    out.push(0);
                }
            }
        }
        out
    }

    pub fn to_json(&self, name: usize) -> Value {
        json!({
            "name": name,
            "symtab_l": self.local_vars,
            "symtab_g": self.global_vars,
            "symtab_f": self.functions,
            "instructions": self.instructions_hex(),
            "evaluate_once": self.evaluate_once,
        })
    }
}

/// Compila una lista de expresiones al objeto `programs` de `scripts.json`.
pub fn compile_programs(expressions: &[String]) -> Value {
    let programs: Vec<Value> = expressions
        .iter()
        .enumerate()
        .map(|(index, expression)| Program::from_expression(expression).to_json(index))
        .collect();
    json!({ "programs": programs })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_plus_two_bytecode() {
        let program = Program::from_expression("1+2");
        assert_eq!(
            program.instructions_hex(),
            "120013001480153F80001200130014001540800020000100"
        );
    }

    #[test]
    fn variable_symbol_remap() {
        let program = Program::from_expression("${X}");
        assert_eq!(program.local_vars, vec!["mascot.x"]);
        assert!(program.evaluate_once);
    }

    #[test]
    fn conditional_symbol_not_evaluated_once() {
        let program = Program::from_expression("#{X}");
        assert!(!program.evaluate_once);
    }

    #[test]
    fn prepare_string_rewrites_random() {
        assert_eq!(
            prepare_string("${math.random*2}").unwrap(),
            "math.random()*2"
        );
    }
}
