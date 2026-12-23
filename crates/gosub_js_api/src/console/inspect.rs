//! A JS value as `console.dir` and `console.table` show it. The binding walks the value
//! into an [`Inspected`]; this turns it into text.
//!
//! The Console Standard leaves the format to the implementation ("generic JavaScript object
//! formatting"). This one is Node's: `util.inspect` on one line for an item, the layout of
//! Node's `console.table` for a table, with ASCII borders.

use std::collections::{HashMap, HashSet};
use std::fmt;

use super::{CUT, MAX_CALL_TEXT};

/// How deep the binding walks: the properties of the value and of two levels below it are
/// shown, an object further down is [`Inspected::Nested`]. Node's default.
pub const DEPTH: usize = 2;

/// The most entries of one array or object that are shown; the rest is counted. Node's
/// `maxArrayLength`.
pub const MAX_ENTRIES: usize = 100;

/// The most characters of one table cell; a longer one is cut and marked.
pub(crate) const MAX_CELL: usize = 200;

/// The header of a table's column of values.
const VALUES: &str = "Values";

/// A value as the console shows it.
#[derive(Debug, Clone, PartialEq)]
pub enum Inspected {
    /// A string, shown quoted.
    String(String),
    /// Any other primitive, as its text.
    Primitive(String),
    /// A function, by its name; empty for an anonymous one.
    Function(String),
    /// A class, by its name (empty for an anonymous one) and the name of the class it extends.
    Class(String, Option<String>),
    /// The first elements of an array, and how many more it has.
    Array(Vec<Inspected>, usize),
    /// The first own enumerable properties of an object, and how many more it has.
    Object(Vec<(String, Inspected)>, usize),
    /// The first entries of a map, key and value, how many more it has, and its own enumerable
    /// properties, which Node writes after the entries. Only `table` walks a map into this,
    /// and only in a cell with its properties; `dir` shows it by its size.
    Map(Vec<(Inspected, Inspected)>, usize, Vec<(String, Inspected)>),
    /// The first values of a set, how many more it has, and its properties. As [`Inspected::Map`].
    Set(Vec<Inspected>, usize, Vec<(String, Inspected)>),
    /// An array or object with what goes before it: its class (`Foo `, see [`prefix`]), or an
    /// error's stack.
    Prefixed(String, Box<Inspected>),
    /// An array or object below [`DEPTH`], as its class in brackets: `[Object]`, `[Foo]`.
    Nested(String),
    /// An object that holds itself, seen again.
    Circular,
}

impl Inspected {
    /// The rows of a table: the entries of an array or an object, with their keys. `None`
    /// for anything else, which is no table.
    fn rows(&self) -> Option<Vec<(String, &Inspected)>> {
        match self {
            Inspected::Array(items, _) => Some(items.iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect()),
            Inspected::Object(entries, _) => Some(entries.iter().map(|(k, v)| (k.clone(), v)).collect()),
            _ => None,
        }
    }

    /// `self` as a table, one line per row, as Node's `console.table` lays it out: an
    /// `(index)` column, a column per key of the rows that are arrays or objects, and a
    /// `Values` column for the rows that are not. A map or set is a row per entry, as Node
    /// shows it: an `(iteration index)` column, a `Key` column for a map, and `Values`. `None`
    /// when `self` is no array, object, map or set. With `properties`, the columns are
    /// `properties`, in that order, a name given twice shown once, and a row's cell of a
    /// column is its entry of that name; a map or set ignores them, as in Node.
    ///
    /// The table stays within [`MAX_CALL_TEXT`]: a cell is cut at [`MAX_CELL`] characters,
    /// at most [`MAX_ENTRIES`] columns are shown, and the rows that do not fit are left out
    /// whole and counted on a last line. Control characters are escaped, so a row is one line.
    #[must_use]
    pub fn table(&self, properties: Option<&[String]>) -> Option<String> {
        self.layout(properties, false)
    }

    /// [`Inspected::table`] with the columns `headers`, a row holding its cells keyed by
    /// their column's position in `headers` (`"0"`, `"1"`, ...): two columns can have the
    /// same text, as a header shows only the start of a long key.
    #[must_use]
    pub(crate) fn table_by_position(&self, headers: &[String]) -> Option<String> {
        self.layout(Some(headers), true)
    }

    fn layout(&self, properties: Option<&[String]>, by_position: bool) -> Option<String> {
        const INDEX: &str = "(index)";

        if let Some(table) = self.entries_table() {
            return Some(table);
        }
        let rows = self.rows()?;
        let not_walked = match self {
            Inspected::Array(_, more) | Inspected::Object(_, more) => *more,
            _ => 0,
        };

        // each column's header and the key of its cells in a row
        let mut columns: Vec<(String, String)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut more_columns = 0;
        let mut add = |header: &str, key: String, columns: &mut Vec<(String, String)>| {
            if seen.insert(key.clone()) {
                if columns.len() < MAX_ENTRIES {
                    columns.push((header.to_owned(), key));
                } else {
                    more_columns += 1;
                }
            }
        };
        let mut has_values = false;
        if let Some(properties) = properties {
            for (position, header) in properties.iter().enumerate() {
                let key = if by_position {
                    position.to_string()
                } else {
                    header.clone()
                };
                add(header, key, &mut columns);
            }
        }
        for (_, row) in &rows {
            match row.rows() {
                Some(cells) if properties.is_none() => {
                    for (key, _) in cells {
                        add(&key, key.clone(), &mut columns);
                    }
                }
                Some(_) => {}
                None => has_values = true,
            }
        }

        let mut header = vec![cell(INDEX)];
        header.extend(columns.iter().map(|(column, _)| cell(column)));
        if has_values {
            header.push(cell(VALUES));
        }

        let body: Vec<Vec<String>> = rows
            .iter()
            .map(|(index, row)| {
                let mut line = vec![cell(index)];
                let cells: Option<HashMap<String, &Inspected>> = row.rows().map(|cells| cells.into_iter().collect());
                for (_, key) in &columns {
                    let value = cells.as_ref().and_then(|cells| cells.get(key));
                    line.push(value.map(|value| cell(&value.to_string())).unwrap_or_default());
                }
                if has_values {
                    line.push(if cells.is_none() {
                        cell(&row.to_string())
                    } else {
                        String::new()
                    });
                }
                line
            })
            .collect();

        Some(layout(
            header,
            body,
            columns.len(),
            has_values,
            more_columns,
            not_walked,
        ))
    }

    /// A map or set as a table: a row per entry, its `(iteration index)`, the key of a map and
    /// the value. `None` for anything else.
    fn entries_table(&self) -> Option<String> {
        let (body, more, key): (Vec<Vec<String>>, usize, bool) = match self {
            Inspected::Map(pairs, more, _) => {
                let body = pairs
                    .iter()
                    .enumerate()
                    .map(|(i, (k, v))| vec![cell(&i.to_string()), cell(&k.to_string()), cell(&v.to_string())])
                    .collect();
                (body, *more, true)
            }
            Inspected::Set(values, more, _) => {
                let body = values
                    .iter()
                    .enumerate()
                    .map(|(i, v)| vec![cell(&i.to_string()), cell(&v.to_string())])
                    .collect();
                (body, *more, false)
            }
            _ => return None,
        };
        let mut header = vec![cell("(iteration index)")];
        if key {
            header.push(cell("Key"));
        }
        header.push(cell(VALUES));
        Some(layout(header, body, usize::from(key), true, 0, more))
    }
}

/// `header` and the lines of `body` laid out as a table within [`MAX_CALL_TEXT`]. The cells of
/// a line are its index, then `columns` cells of the data's columns, then a `Values` cell when
/// `has_values`. `more_columns` and `not_walked` count columns and rows the data left out.
fn layout(
    mut header: Vec<String>,
    mut body: Vec<Vec<String>>,
    columns: usize,
    has_values: bool,
    mut more_columns: usize,
    not_walked: usize,
) -> String {
    // room kept for the bottom border's line break and the line that counts what is left out
    const FOOTER: usize = 64;

    // The longest a column makes a line, in bytes: its widest cell, padded, and " | ".
    // Columns are dropped from the end until the header, three borders and one row fit,
    // so a table of wide columns still shows a row and its count line.
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for line in &body {
        for (width, cell) in widths.iter_mut().zip(line) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut bytes: Vec<usize> = vec![0; header.len()];
    for line in std::iter::once(&header).chain(&body) {
        for ((most, cell), width) in bytes.iter_mut().zip(line).zip(&widths) {
            *most = (*most).max(cell.len() + width - cell.chars().count() + 3);
        }
    }
    let fixed = 1 + bytes[0] + if has_values { bytes[header.len() - 1] } else { 0 };
    let room = MAX_CALL_TEXT.saturating_sub(FOOTER) / 5;
    let mut kept = 0;
    let mut used = fixed;
    for most in &bytes[1..=columns] {
        if used + most > room {
            break;
        }
        used += most;
        kept += 1;
    }
    more_columns += columns - kept;
    let keep = |line: &mut Vec<String>| {
        line.drain(1 + kept..1 + columns);
    };
    keep(&mut header);
    body.iter_mut().for_each(keep);
    widths.drain(1 + kept..1 + columns);

    let border = widths.iter().fold(String::from("+"), |mut border, &width| {
        border.push_str(&"-".repeat(width + 2));
        border.push('+');
        border
    });
    let line = |cells: &[String]| {
        cells
            .iter()
            .zip(&widths)
            .fold(String::from("|"), |mut line, (cell, &width)| {
                let pad = width - cell.chars().count();
                line.push_str(&format!(" {cell}{} |", " ".repeat(pad)));
                line
            })
    };

    let mut table = format!("{border}\n{}\n{border}", line(&header));
    let mut shown = 0;
    for cells in &body {
        let row = line(cells);
        if table.len() + 1 + row.len() + 1 + border.len() + FOOTER > MAX_CALL_TEXT {
            break;
        }
        table.push('\n');
        table.push_str(&row);
        shown += 1;
    }
    table.push('\n');
    table.push_str(&border);

    let more_rows = body.len() - shown + not_walked;
    for (more, what) in [(more_rows, "row"), (more_columns, "column")] {
        if more > 0 {
            let s = if more == 1 { "" } else { "s" };
            table.push_str(&format!("\n... {more} more {what}{s}"));
        }
    }
    table
}

/// What Node writes before an object of class `constructor` (`None` for one whose prototype is
/// null) with `Symbol.toStringTag` `tag` (empty for none): `Foo `, `Foo [Tag] `,
/// `[Object: null prototype] `. `fallback` names the kind of object (`Object`, `Array`), `size`
/// follows the name (`(2)`). Node's `getPrefix` in `util.inspect`.
pub(crate) fn prefix(constructor: Option<&str>, tag: &str, fallback: &str, size: &str) -> String {
    match constructor {
        None if !tag.is_empty() && tag != fallback => format!("[{fallback}{size}: null prototype] [{tag}] "),
        None => format!("[{fallback}{size}: null prototype] "),
        Some(constructor) if !tag.is_empty() && tag != constructor => format!("{constructor}{size} [{tag}] "),
        Some(constructor) => format!("{constructor}{size} "),
    }
}

/// A date's time value as `Date.prototype.toISOString` writes it (ECMA-262 21.4.4.36),
/// `Invalid Date` for NaN.
pub(crate) fn date(time: f64) -> String {
    const DAY: i64 = 86_400_000;

    if !time.is_finite() {
        return "Invalid Date".to_owned();
    }
    // a time value is an integer within 8.64e15 (21.4.1.31), so this is exact
    let time = time as i64;
    let (days, ms) = (time.div_euclid(DAY), time.rem_euclid(DAY));

    // civil date from days since 1970-01-01, proleptic Gregorian (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);

    let year = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{}{:06}", if year < 0 { '-' } else { '+' }, year.abs())
    };
    format!(
        "{year}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// `text` as one table cell: control characters escaped, cut at [`MAX_CELL`] characters.
fn cell(text: &str) -> String {
    let mut cell = String::new();
    for c in text.chars() {
        match escaped(c) {
            Some(escape) => cell.push_str(&escape),
            None => cell.push(c),
        }
    }
    if cell.chars().count() > MAX_CELL {
        let keep = MAX_CELL - CUT.chars().count();
        cell = cell.chars().take(keep).collect();
        cell.push_str(CUT);
    }
    cell
}

/// The escape of a control character, as Node writes it in a string; `None` for any other.
fn escaped(c: char) -> Option<String> {
    let escape = match c {
        '\n' => "\\n".to_owned(),
        '\r' => "\\r".to_owned(),
        '\t' => "\\t".to_owned(),
        '\u{8}' => "\\b".to_owned(),
        '\u{b}' => "\\v".to_owned(),
        '\u{c}' => "\\f".to_owned(),
        c if c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c) => format!("\\x{:02X}", u32::from(c)),
        _ => return None,
    };
    Some(escape)
}

impl fmt::Display for Inspected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Inspected::String(text) => quoted(f, text),
            Inspected::Primitive(text) => f.write_str(text),
            Inspected::Function(name) if name.is_empty() => f.write_str("[Function (anonymous)]"),
            Inspected::Function(name) => write!(f, "[Function: {name}]"),
            Inspected::Class(name, extends) => {
                let name = if name.is_empty() { "(anonymous)" } else { name };
                match extends {
                    Some(extends) => write!(f, "[class {name} extends {extends}]"),
                    None => write!(f, "[class {name}]"),
                }
            }
            Inspected::Array(items, more) => {
                let items = items.iter().map(ToString::to_string);
                entries(f, ('[', ']'), items, *more)
            }
            Inspected::Object(properties, more) => {
                let properties = properties.iter().map(|(k, v)| Property(k, v).to_string());
                entries(f, ('{', '}'), properties, *more)
            }
            Inspected::Map(pairs, more, properties) => {
                let pairs = pairs.iter().map(|(k, v)| format!("{k} => {v}"));
                collection(f, pairs, *more, properties)
            }
            Inspected::Set(values, more, properties) => {
                let values = values.iter().map(ToString::to_string);
                collection(f, values, *more, properties)
            }
            Inspected::Prefixed(prefix, inner) => write!(f, "{prefix}{inner}"),
            Inspected::Nested(name) => f.write_str(name),
            Inspected::Circular => f.write_str("[Circular]"),
        }
    }
}

/// `key: value`, the key quoted unless it is an identifier.
struct Property<'a>(&'a str, &'a Inspected);

impl fmt::Display for Property<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if is_identifier(self.0) {
            f.write_str(self.0)?;
        } else {
            quoted(f, self.0)?;
        }
        write!(f, ": {}", self.1)
    }
}

/// `[ a, b ]` or `{ a, b }`, `[]` when empty, with `... n more items` after the last.
fn entries(
    f: &mut fmt::Formatter<'_>,
    (open, close): (char, char),
    items: impl Iterator<Item = String>,
    more: usize,
) -> fmt::Result {
    let mut items: Vec<String> = items.collect();
    if more > 0 {
        let s = if more == 1 { "" } else { "s" };
        items.push(format!("... {more} more item{s}"));
    }
    if items.is_empty() {
        write!(f, "{open}{close}")
    } else {
        write!(f, "{open} {} {close}", items.join(", "))
    }
}

/// The body of a map or set: `{ a, b, ... n more items, key: value }`, its own properties after
/// its entries, as Node writes them.
fn collection(
    f: &mut fmt::Formatter<'_>,
    items: impl Iterator<Item = String>,
    more: usize,
    properties: &[(String, Inspected)],
) -> fmt::Result {
    let mut items: Vec<String> = items.collect();
    if more > 0 {
        let s = if more == 1 { "" } else { "s" };
        items.push(format!("... {more} more item{s}"));
    }
    items.extend(properties.iter().map(|(k, v)| Property(k, v).to_string()));
    entries(f, ('{', '}'), items.into_iter(), 0)
}

/// `text` quoted as Node quotes it: in single quotes, in double or back quotes when it holds
/// a single quote and not the other one, with `\` and control characters escaped.
fn quoted(f: &mut fmt::Formatter<'_>, text: &str) -> fmt::Result {
    let quote = ['\'', '"', '`']
        .into_iter()
        .find(|quote| !text.contains(*quote))
        .unwrap_or('\'');
    write!(f, "{quote}")?;
    for c in text.chars() {
        match c {
            '\\' => f.write_str("\\\\")?,
            c if c == quote => write!(f, "\\{c}")?,
            c => match escaped(c) {
                Some(escape) => f.write_str(&escape)?,
                None => write!(f, "{c}")?,
            },
        }
    }
    write!(f, "{quote}")
}

/// A key that needs no quotes: an ASCII identifier.
fn is_identifier(key: &str) -> bool {
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

#[cfg(test)]
mod tests {
    use super::Inspected::{Array, Circular, Class, Function, Nested, Object, Prefixed, Primitive};
    use super::*;

    fn string(text: &str) -> Inspected {
        Inspected::String(text.to_owned())
    }

    fn number(n: u32) -> Inspected {
        Primitive(n.to_string())
    }

    fn object(entries: &[(&str, Inspected)]) -> Inspected {
        Object(entries.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect(), 0)
    }

    #[test]
    fn an_item_shows_as_node_shows_it_on_one_line() {
        let cases = [
            (object(&[("x", number(1))]), "{ x: 1 }"),
            (Array(vec![number(1), string("a")], 0), "[ 1, 'a' ]"),
            (object(&[]), "{}"),
            (Array(vec![], 0), "[]"),
            (string("a"), "'a'"),
            (string("it's a \\ \n"), r#""it's a \\ \n""#),
            (string("it's \"q\""), r#"`it's "q"`"#),
            (string("'\"`"), r#"'\'"`'"#),
            (
                string("\r\t\u{8}\u{b}\u{c}\u{1}\u{7f}\u{85}\u{9b}\u{a0}"),
                "'\\r\\t\\b\\v\\f\\x01\\x7F\\x85\\x9B\u{a0}'",
            ),
            (Primitive("undefined".to_owned()), "undefined"),
            (Function("f".to_owned()), "[Function: f]"),
            (Function(String::new()), "[Function (anonymous)]"),
            (Nested("[Object]".to_owned()), "[Object]"),
            (Nested("[Array]".to_owned()), "[Array]"),
            (object(&[("self", Circular)]), "{ self: [Circular] }"),
            (
                object(&[
                    ("a-b", number(1)),
                    ("_$1", number(2)),
                    ("1", number(3)),
                    ("", number(4)),
                ]),
                "{ 'a-b': 1, _$1: 2, '1': 3, '': 4 }",
            ),
            (
                object(&[("a", object(&[("b", object(&[("c", Nested("[Object]".to_owned()))]))]))]),
                "{ a: { b: { c: [Object] } } }",
            ),
            (Array(vec![number(1)], 1), "[ 1, ... 1 more item ]"),
            (Array(vec![], 5), "[ ... 5 more items ]"),
            (
                Object(vec![("a".to_owned(), number(1))], 2),
                "{ a: 1, ... 2 more items }",
            ),
        ];
        for (item, text) in cases {
            assert_eq!(item.to_string(), text);
        }
    }

    #[test]
    fn a_class_is_written_as_node_writes_it() {
        let foo = Prefixed("Foo ".to_owned(), Box::new(object(&[("a", number(1))])));
        let cases = [
            (foo.clone(), "Foo { a: 1 }"),
            (object(&[("f", foo)]), "{ f: Foo { a: 1 } }"),
            (Class("K".to_owned(), None), "[class K]"),
            (Class(String::new(), None), "[class (anonymous)]"),
            (Class("K".to_owned(), Some("B".to_owned())), "[class K extends B]"),
            (Nested("[Foo]".to_owned()), "[Foo]"),
        ];
        for (item, text) in cases {
            assert_eq!(item.to_string(), text);
        }
        assert_eq!(prefix(Some("Foo"), "", "Object", ""), "Foo ");
        assert_eq!(prefix(Some("Object"), "Math", "Object", ""), "Object [Math] ");
        assert_eq!(prefix(Some("Map"), "Map", "Map", "(1)"), "Map(1) ");
        assert_eq!(prefix(Some("M"), "Map", "Map", "(1)"), "M(1) [Map] ");
        assert_eq!(prefix(None, "", "Object", ""), "[Object: null prototype] ");
        assert_eq!(prefix(None, "T", "Array", "(2)"), "[Array(2): null prototype] [T] ");
        assert_eq!(prefix(None, "Object", "Object", ""), "[Object: null prototype] ");
    }

    #[test]
    fn an_array_of_objects_is_a_table_with_a_column_per_key() {
        let data = Array(
            vec![
                object(&[("a", number(1))]),
                object(&[("b", string("x")), ("a", number(22))]),
            ],
            0,
        );
        assert_eq!(
            data.table(None).unwrap(),
            "\
+---------+----+-----+
| (index) | a  | b   |
+---------+----+-----+
| 0       | 1  |     |
| 1       | 22 | 'x' |
+---------+----+-----+"
        );
    }

    #[test]
    fn rows_that_are_no_objects_go_in_a_values_column() {
        let data = object(&[("p", number(1)), ("q", object(&[("a", number(2))])), ("r", string("s"))]);
        assert_eq!(
            data.table(None).unwrap(),
            "\
+---------+---+--------+
| (index) | a | Values |
+---------+---+--------+
| p       |   | 1      |
| q       | 2 |        |
| r       |   | 's'    |
+---------+---+--------+"
        );
    }

    #[test]
    fn properties_pick_the_columns_of_a_table_by_name() {
        let data = Array(
            vec![
                object(&[("a", number(1)), ("b", number(2)), ("c", number(3))]),
                number(4),
            ],
            0,
        );
        let properties = ["c".to_owned(), "a".to_owned(), "zz".to_owned(), "c".to_owned()];
        assert_eq!(
            data.table(Some(&properties)).unwrap(),
            "\
+---------+---+---+----+--------+
| (index) | c | a | zz | Values |
+---------+---+---+----+--------+
| 0       | 3 | 1 |    |        |
| 1       |   |   |    | 4      |
+---------+---+---+----+--------+"
        );
    }

    #[test]
    fn the_binding_keys_the_cells_of_its_columns_by_position() {
        // a row read by column holds its cells by the column's position in properties
        let data = Array(vec![object(&[("0", number(3)), ("1", number(1))]), number(4)], 0);
        let properties = ["c".to_owned(), "a".to_owned(), "zz".to_owned()];
        assert_eq!(
            data.table_by_position(&properties).unwrap(),
            "\
+---------+---+---+----+--------+
| (index) | c | a | zz | Values |
+---------+---+---+----+--------+
| 0       | 3 | 1 |    |        |
| 1       |   |   |    | 4      |
+---------+---+---+----+--------+"
        );
        assert_eq!(
            data.table_by_position(&[]).unwrap(),
            "\
+---------+--------+
| (index) | Values |
+---------+--------+
| 0       |        |
| 1       | 4      |
+---------+--------+"
        );
        // two columns may have the same text
        let data = Array(vec![object(&[("0", number(1)), ("1", number(2))])], 0);
        let properties = ["k".to_owned(), "k".to_owned()];
        assert_eq!(
            data.table_by_position(&properties).unwrap(),
            "\
+---------+---+---+
| (index) | k | k |
+---------+---+---+
| 0       | 1 | 2 |
+---------+---+---+"
        );
    }

    #[test]
    fn arrays_in_a_table_have_their_indices_as_columns_and_nested_values_inline() {
        let data = Array(
            vec![
                Array(vec![number(1), number(2)], 0),
                object(&[("o", object(&[("y", number(1))]))]),
            ],
            0,
        );
        assert_eq!(
            data.table(None).unwrap(),
            "\
+---------+---+---+----------+
| (index) | 0 | 1 | o        |
+---------+---+---+----------+
| 0       | 1 | 2 |          |
| 1       |   |   | { y: 1 } |
+---------+---+---+----------+"
        );
    }

    #[test]
    fn an_empty_table_has_only_its_header_and_wide_text_is_padded_by_character() {
        assert_eq!(
            Array(vec![], 0).table(None).unwrap(),
            "\
+---------+
| (index) |
+---------+
+---------+"
        );
        let data = Array(
            vec![object(&[(
                "a",
                string("\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}"),
            )])],
            0,
        );
        assert_eq!(
            data.table(None).unwrap(),
            "\
+---------+------------+
| (index) | a          |
+---------+------------+
| 0       | '\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}' |
+---------+------------+"
        );
    }

    #[test]
    fn control_characters_in_a_table_are_escaped_so_a_row_is_one_line() {
        let data = Object(
            vec![(
                "a\nb\u{85}".to_owned(),
                object(&[("k\r1", Primitive("Symbol(x\ty)".to_owned()))]),
            )],
            0,
        );
        assert_eq!(
            data.table(None).unwrap(),
            "\
+----------+--------------+
| (index)  | k\\r1         |
+----------+--------------+
| a\\nb\\x85 | Symbol(x\\ty) |
+----------+--------------+"
        );
    }

    #[test]
    fn a_long_cell_is_cut_and_marked() {
        let data = Array(vec![object(&[("a", Primitive("x".repeat(MAX_CELL + 50)))])], 0);
        let table = data.table(None).unwrap();
        let cell = format!("{}{CUT}", "x".repeat(MAX_CELL - CUT.chars().count()));
        assert!(table.contains(&format!("| 0       | {cell} |")), "{table}");
    }

    #[test]
    fn a_table_stays_within_the_bound_and_counts_what_it_leaves_out() {
        // rows that each take MAX_CELL: they do not all fit
        let rows: Vec<Inspected> = (0..100)
            .map(|_| {
                let cells: Vec<(String, Inspected)> = (0..5)
                    .map(|i| (format!("c{i}"), Primitive("y".repeat(MAX_CELL))))
                    .collect();
                Object(cells, 0)
            })
            .collect();
        let table = Array(rows, 7).table(None).unwrap();
        assert!(table.len() <= MAX_CALL_TEXT, "{}", table.len());
        let lines: Vec<&str> = table.lines().collect();
        let shown = lines.len() - 5;
        assert!(shown > 0 && shown < 100, "{shown}");
        assert_eq!(lines[lines.len() - 1], format!("... {} more rows", 100 - shown + 7));
        assert!(lines[lines.len() - 2].starts_with("+-"));

        // more columns than are shown
        let wide = Array(
            vec![Object((0..150).map(|i| (format!("k{i}"), number(i))).collect(), 0)],
            0,
        );
        let table = wide.table(None).unwrap();
        assert!(table.ends_with("\n... 50 more columns"), "{table}");
        assert!(table.contains("| k99 |") && !table.contains("k100"));

        // what the walk left out is counted too
        let table = Array(vec![number(1)], 1).table(None).unwrap();
        assert!(table.ends_with("+\n... 1 more row"), "{table}");
    }

    #[test]
    fn a_date_is_written_as_to_iso_string_writes_it() {
        assert_eq!(date(0.0), "1970-01-01T00:00:00.000Z");
        assert_eq!(date(951_782_400_000.0 + 3_723_004.0), "2000-02-29T01:02:03.004Z");
        assert_eq!(date(-1.0), "1969-12-31T23:59:59.999Z");
        assert_eq!(date(253_402_300_800_000.0), "+010000-01-01T00:00:00.000Z");
        assert_eq!(date(-62_198_755_200_000.0), "-000001-01-01T00:00:00.000Z");
        assert_eq!(date(8.64e15), "+275760-09-13T00:00:00.000Z");
        assert_eq!(date(f64::NAN), "Invalid Date");
    }

    #[test]
    fn wide_columns_are_dropped_so_the_header_and_a_row_fit() {
        for key in ["k".repeat(MAX_CELL), "\u{1F600}".repeat(MAX_CELL)] {
            let row: Vec<(String, Inspected)> = (0..100).map(|i| (format!("{key}{i}"), number(i))).collect();
            let table = Array(vec![Object(row, 0)], 0).table(None).unwrap();
            assert!(table.len() <= MAX_CALL_TEXT, "{}", table.len());
            let lines: Vec<&str> = table.lines().collect();
            assert_eq!(lines.len(), 6, "{table}");
            assert!(lines[3].starts_with("| 0 ") && lines[4].starts_with("+-"));
            // " | " sits between two cells: one per data column after the index
            let shown = lines[1].matches(" | ").count();
            assert!(shown > 0 && shown < 100, "{shown}");
            assert_eq!(lines[5], format!("... {} more columns", 100 - shown));
        }
    }

    #[test]
    fn a_map_or_set_is_a_table_of_its_entries() {
        let map = Inspected::Map(
            vec![(string("a"), number(1)), (string("b"), object(&[("x", number(2))]))],
            0,
            vec![],
        );
        let table = "\
+-------------------+-----+----------+
| (iteration index) | Key | Values   |
+-------------------+-----+----------+
| 0                 | 'a' | 1        |
| 1                 | 'b' | { x: 2 } |
+-------------------+-----+----------+";
        assert_eq!(map.table(None).unwrap(), table);
        // properties are ignored, as in Node
        assert_eq!(map.table(Some(&["x".to_owned()])).unwrap(), table);
        let set = Inspected::Set(vec![string("p"), object(&[("y", number(3))])], 0, vec![]);
        assert_eq!(
            set.table(Some(&["y".to_owned()])).unwrap(),
            "\
+-------------------+----------+
| (iteration index) | Values   |
+-------------------+----------+
| 0                 | 'p'      |
| 1                 | { y: 3 } |
+-------------------+----------+"
        );
        assert_eq!(
            Inspected::Map(vec![], 0, vec![]).table(None).unwrap(),
            "\
+-------------------+-----+--------+
| (iteration index) | Key | Values |
+-------------------+-----+--------+
+-------------------+-----+--------+"
        );
        assert_eq!(
            Inspected::Set(vec![], 0, vec![]).table(None).unwrap(),
            "\
+-------------------+--------+
| (iteration index) | Values |
+-------------------+--------+
+-------------------+--------+"
        );
    }

    #[test]
    fn a_map_or_set_table_counts_the_entries_it_leaves_out_and_stays_within_the_bound() {
        let table = Inspected::Set(vec![number(1)], 2, vec![]).table(None).unwrap();
        assert!(table.ends_with("+\n... 2 more rows"), "{table}");
        // entries that each take two cells of MAX_CELL: they do not all fit
        let wide = Primitive("y".repeat(MAX_CELL));
        let map = Inspected::Map(vec![(wide.clone(), wide); 200], 0, vec![]);
        let table = map.table(None).unwrap();
        assert!(table.len() <= MAX_CALL_TEXT, "{}", table.len());
        let lines: Vec<&str> = table.lines().collect();
        let shown = lines.len() - 5;
        assert!(shown > 0 && shown < 200, "{shown}");
        assert_eq!(lines[lines.len() - 1], format!("... {} more rows", 200 - shown));
        // a key or value is one line in its cell
        let map = Inspected::Map(vec![(string("a\nb"), string("c\td"))], 0, vec![]);
        assert!(map
            .table(None)
            .unwrap()
            .contains(r"| 0                 | 'a\nb' | 'c\td' |"));
    }

    #[test]
    fn a_map_or_set_is_written_as_the_body_node_writes_after_its_class() {
        let cases = [
            (
                Inspected::Map(vec![(string("a"), number(1)), (number(2), string("b"))], 0, vec![]),
                "{ 'a' => 1, 2 => 'b' }",
            ),
            (Inspected::Map(vec![], 3, vec![]), "{ ... 3 more items }"),
            (
                Inspected::Set(vec![string("p"), number(1)], 1, vec![]),
                "{ 'p', 1, ... 1 more item }",
            ),
            (Inspected::Set(vec![], 0, vec![]), "{}"),
            // its own properties after the entries, as Node writes them in a cell
            (
                Inspected::Map(vec![(number(1), number(2))], 1, vec![("p".to_owned(), number(3))]),
                "{ 1 => 2, ... 1 more item, p: 3 }",
            ),
            (Inspected::Set(vec![], 0, vec![("p".to_owned(), number(3))]), "{ p: 3 }"),
        ];
        for (item, text) in cases {
            assert_eq!(item.to_string(), text);
        }
    }

    #[test]
    fn a_primitive_or_function_is_no_table() {
        for item in [
            string("s"),
            number(1),
            Function("f".to_owned()),
            Circular,
            Nested("[Array]".to_owned()),
            Class("K".to_owned(), None),
        ] {
            assert_eq!(item.table(None), None);
        }
    }
}
