//! Lightweight syntax tokenizer producing `rune::Span` runs for code previews.

use rune::{Color, Span};

const KEYWORDS: &[&str] = &[
    "pub", "fn", "let", "mut", "struct", "enum", "impl", "trait", "use", "mod", "match", "if", "else",
    "for", "while", "loop", "return", "async", "await", "move", "const", "static", "type", "where",
    "true", "false", "func", "var", "import", "export", "function", "class", "interface", "def",
    "from", "select", "insert", "update", "delete", "create", "table", "in", "as", "self", "Self",
    "package", "defer", "go", "chan", "map", "nil", "range", "switch", "case", "default", "break",
    "continue", "string", "int", "byte", "error", "bool", "float64", "uint64", "any",
];

/// Formats code with subtle 1-based line numbers and returns `(formatted_text, spans)`.
pub fn highlight_code(src: &str, dark: bool, max_lines: usize) -> (String, Vec<Span>) {
    let kw_col = if dark { rgb(0xFF, 0x8A, 0xB6) } else { rgb(0xC4, 0x1A, 0x68) };
    let fn_col = if dark { rgb(0x8E, 0xC5, 0xFF) } else { rgb(0x0C, 0x63, 0xC9) };
    let str_col = if dark { rgb(0xA7, 0xDF, 0x8E) } else { rgb(0x2B, 0x7A, 0x2B) };
    let ty_col = if dark { rgb(0xFF, 0xD0, 0x80) } else { rgb(0x9C, 0x5B, 0x00) };
    let cm_col = if dark { rgb(0x7E, 0x85, 0x99) } else { rgb(0x6E, 0x76, 0x88) };
    let ln_col = if dark { Color::WHITE.alpha(0.28) } else { Color::BLACK.alpha(0.30) };

    let mut out = String::new();
    let mut spans = Vec::new();

    for (idx, line) in src.lines().take(max_lines).enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let ln_start = out.len();
        let prefix = format!("{:>2}  ", idx + 1);
        out.push_str(&prefix);
        spans.push(Span::new(ln_start, out.len()).color(ln_col));

        let code_start = out.len();
        out.push_str(line);
        tokenize_line(line, code_start, kw_col, fn_col, str_col, ty_col, cm_col, &mut spans);
    }

    (out, spans)
}

#[allow(clippy::too_many_arguments)]
fn tokenize_line(
    line: &str,
    base: usize,
    kw_col: Color,
    fn_col: Color,
    str_col: Color,
    ty_col: Color,
    cm_col: Color,
    spans: &mut Vec<Span>,
) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        // Line comment `//` or `# `
        if (b == b'/' && bytes.get(i + 1) == Some(&b'/'))
            || (b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()))
        {
            spans.push(Span::new(base + i, base + bytes.len()).color(cm_col));
            return;
        }
        // Quoted string (double, single, or Go/JS backtick)
        if b == b'"' || b == b'\'' || b == b'`' {
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if quote != b'`' && bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            spans.push(Span::new(base + start, base + i).color(str_col));
            continue;
        }
        // Identifier / keyword / type / function call
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            if KEYWORDS.contains(&word) {
                spans.push(Span::new(base + start, base + i).color(kw_col));
            } else if bytes.get(i) == Some(&b'(') {
                spans.push(Span::new(base + start, base + i).color(fn_col));
            } else if word.as_bytes()[0].is_ascii_uppercase() && word.len() > 1 {
                spans.push(Span::new(base + start, base + i).color(ty_col));
            }
            continue;
        }
        // Number literal
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_') {
                i += 1;
            }
            spans.push(Span::new(base + start, base + i).color(ty_col));
            continue;
        }
        i += 1;
    }
}

fn srgb_to_linear(c: u8) -> f32 {
    let s = c as f32 / 255.0;
    if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
}

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color {
        r: srgb_to_linear(r),
        g: srgb_to_linear(g),
        b: srgb_to_linear(b),
        a: 1.0,
    }
}
