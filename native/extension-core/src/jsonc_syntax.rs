use jsonc_parser::{Scanner, ScannerOptions, tokens::Token};
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Object,
    Array,
    String,
    Boolean(bool),
    Number,
    Null,
    ObjectEnd,
    ArrayEnd,
    Colon,
    Comma,
}

pub struct Span {
    pub kind: Kind,
    pub bytes: Range<usize>,
}

pub struct Property {
    pub name: Range<usize>,
    pub value: Span,
}

pub struct Cursor<'a> {
    input: &'a str,
    scanner: Scanner<'a>,
    origin: usize,
    end: usize,
    pending: Vec<Need>,
}

#[derive(Clone, Copy)]
enum Need {
    ObjectKey,
    ObjectSeparator,
    ArrayValue,
    ArraySeparator,
}

const OPTIONS: ScannerOptions = ScannerOptions {
    allow_single_quoted_strings: false,
    allow_hexadecimal_numbers: false,
    allow_unary_plus_numbers: false,
    allow_bare_decimal_point_numbers: false,
    allow_non_finite_numbers: false,
    allow_extended_string_escapes: false,
};

impl<'a> Cursor<'a> {
    fn new(input: &'a str, origin: usize) -> Self {
        Self {
            scanner: Scanner::new(input, &OPTIONS),
            input,
            origin,
            end: 0,
            pending: Vec::new(),
        }
    }

    pub fn document(input: &'a str) -> Option<Span> {
        let mut cursor = Self::new(input, 0);
        let first = cursor.required()?;
        let root = cursor.value(first)?;
        cursor.token().ok()?.is_none().then_some(root)
    }

    pub fn properties(input: &'a str, span: &Span) -> Option<Vec<Property>> {
        let mut cursor = Self::container(input, span, Kind::Object)?;
        let mut properties = Vec::new();
        loop {
            let key = cursor.required()?;
            if key.kind == Kind::ObjectEnd {
                break;
            }
            if key.kind != Kind::String || cursor.required()?.kind != Kind::Colon {
                return None;
            }
            let first = cursor.required()?;
            properties.push(Property {
                name: key.bytes,
                value: cursor.value(first)?,
            });
            if cursor.separator(Kind::ObjectEnd)? {
                break;
            }
        }
        Some(properties)
    }

    pub fn elements(input: &'a str, span: &Span) -> Option<Vec<Span>> {
        let mut cursor = Self::container(input, span, Kind::Array)?;
        let mut elements = Vec::new();
        loop {
            let first = cursor.required()?;
            if first.kind == Kind::ArrayEnd {
                break;
            }
            elements.push(cursor.value(first)?);
            if cursor.separator(Kind::ArrayEnd)? {
                break;
            }
        }
        Some(elements)
    }

    fn container(input: &'a str, span: &Span, kind: Kind) -> Option<Self> {
        if span.kind != kind {
            return None;
        }
        let mut cursor = Self::new(input.get(span.bytes.clone())?, span.bytes.start);
        cursor.required()?;
        Some(cursor)
    }

    fn required(&mut self) -> Option<Span> {
        self.token().ok().flatten()
    }

    fn token(&mut self) -> Result<Option<Span>, ()> {
        loop {
            let token = self.scanner.scan().map_err(|_| ())?;
            let start = self.scanner.token_start();
            let end = self.scanner.token_end();
            if !self.input[self.end..start]
                .bytes()
                .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
            {
                return Err(());
            }
            self.end = end;
            let kind = match token {
                None => return Ok(None),
                Some(Token::CommentBlock(_) | Token::CommentLine(_)) => continue,
                Some(Token::OpenBrace) => Kind::Object,
                Some(Token::OpenBracket) => Kind::Array,
                Some(Token::CloseBrace) => Kind::ObjectEnd,
                Some(Token::CloseBracket) => Kind::ArrayEnd,
                Some(Token::Colon) => Kind::Colon,
                Some(Token::Comma) => Kind::Comma,
                Some(Token::String(_)) => {
                    // The scanner's string fast path permits literal controls.
                    if self.input[start..end].bytes().any(|b| b < 0x20) {
                        return Err(());
                    }
                    Kind::String
                }
                Some(Token::Boolean(value)) => Kind::Boolean(value),
                Some(Token::Number(_)) => Kind::Number,
                Some(Token::Null) => Kind::Null,
                Some(Token::Word(_)) => return Err(()),
            };
            return Ok(Some(Span {
                kind,
                bytes: (self.origin + start)..(self.origin + end),
            }));
        }
    }

    fn separator(&mut self, close: Kind) -> Option<bool> {
        match self.required()?.kind {
            Kind::Comma => Some(false),
            kind if kind == close => Some(true),
            _ => None,
        }
    }

    fn enter(&mut self, kind: Kind) -> Option<()> {
        match kind {
            Kind::Object => self.pending.push(Need::ObjectKey),
            Kind::Array => self.pending.push(Need::ArrayValue),
            Kind::Boolean(_) | Kind::String | Kind::Number | Kind::Null => {}
            _ => return None,
        }
        Some(())
    }

    fn value(&mut self, first: Span) -> Option<Span> {
        self.enter(first.kind)?;
        // Validate nested values iteratively, retaining only the requested value
        // span. Unrelated sections don't build an AST or consume call-stack depth.
        while let Some(need) = self.pending.pop() {
            match need {
                Need::ObjectKey => match self.required()?.kind {
                    Kind::ObjectEnd => {}
                    Kind::String if self.required()?.kind == Kind::Colon => {
                        self.pending.push(Need::ObjectSeparator);
                        let kind = self.required()?.kind;
                        self.enter(kind)?;
                    }
                    _ => return None,
                },
                Need::ArrayValue => {
                    let kind = self.required()?.kind;
                    if kind != Kind::ArrayEnd {
                        self.pending.push(Need::ArraySeparator);
                        self.enter(kind)?;
                    }
                }
                Need::ObjectSeparator => {
                    if !self.separator(Kind::ObjectEnd)? {
                        self.pending.push(Need::ObjectKey);
                    }
                }
                Need::ArraySeparator => {
                    if !self.separator(Kind::ArrayEnd)? {
                        self.pending.push(Need::ArrayValue);
                    }
                }
            }
        }
        Some(Span {
            kind: first.kind,
            bytes: first.bytes.start..(self.origin + self.end),
        })
    }
}
