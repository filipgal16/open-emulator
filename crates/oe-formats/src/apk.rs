//! What an app calls itself and the picture it shows, read out of its APK.
//!
//! An APK keeps both behind two binary formats: `AndroidManifest.xml` names them, and
//! `resources.arsc` says what each name stands for on which kind of screen and in which language.
//! The picture itself is a bitmap, or a drawing in Android's own XML. The answer here is always an
//! SVG, so whoever shows it needs to know nothing about Android.
//!
//! Every byte comes from whoever made the app, so nothing here trusts a length or an offset: what
//! cannot be read is left out, and an app that cannot be read at all has no picture.

use std::cell::Cell;
use std::fmt::Write as _;

/// How deep drawings may refer to each other before it is taken for a circle.
const MAX_DEPTH: usize = 12;
/// The most an SVG may grow to, bitmaps included.
const MAX_SVG: usize = 12 << 20;
/// The most pixels a bitmap may have each way: icons have 432 at most.
const MAX_PIXELS: u32 = 2048;
/// How deep XML elements may be nested, and how many there may be.
const MAX_NESTING: usize = 64;
/// How many shapes may cut a drawing at once: each nests the rest of it one deeper.
const MAX_CLIPS: usize = 64;
const MAX_NODES: usize = 20_000;
/// How long one text may be, and all those of one XML file.
const MAX_TEXT: usize = 64 << 10;
const MAX_TEXTS: usize = 4 << 20;
/// How many versions of one resource are looked at, in one APK.
const MAX_VERSIONS: usize = 1_000;
/// How much work a picture or a name may be, counting an element as 1. Resources that name each other several
/// times over would be looked up for ever.
const MAX_WORK: u32 = 20_000;
const LOOKUP: u32 = 10;
const FILE: u32 = 100;

/// The numbers Android gave the attributes read here. Names can be left out of an APK, these cannot.
mod attr {
    pub const LABEL: u32 = 0x0101_0001;
    pub const ICON: u32 = 0x0101_0002;
    pub const NAME: u32 = 0x0101_0003;
    pub const ENABLED: u32 = 0x0101_000e;
    pub const SRC: u32 = 0x0101_0119;
    pub const TINT: u32 = 0x0101_0121;
    pub const DRAWABLE: u32 = 0x0101_0199;
    pub const SHAPE: u32 = 0x0101_019a;
    pub const START_COLOR: u32 = 0x0101_019d;
    pub const END_COLOR: u32 = 0x0101_019e;
    pub const ANGLE: u32 = 0x0101_01a0;
    pub const TYPE: u32 = 0x0101_01a1;
    pub const CENTER_X: u32 = 0x0101_01a2;
    pub const CENTER_Y: u32 = 0x0101_01a3;
    pub const GRADIENT_RADIUS: u32 = 0x0101_01a4;
    pub const COLOR: u32 = 0x0101_01a5;
    pub const LEFT: u32 = 0x0101_01ad;
    pub const TOP: u32 = 0x0101_01ae;
    pub const RIGHT: u32 = 0x0101_01af;
    pub const BOTTOM: u32 = 0x0101_01b0;
    pub const PIVOT_X: u32 = 0x0101_01b5;
    pub const PIVOT_Y: u32 = 0x0101_01b6;
    pub const INSET_LEFT: u32 = 0x0101_01b7;
    pub const INSET_RIGHT: u32 = 0x0101_01b8;
    pub const INSET_TOP: u32 = 0x0101_01b9;
    pub const INSET_BOTTOM: u32 = 0x0101_01ba;
    pub const CENTER_COLOR: u32 = 0x0101_020b;
    pub const ALPHA: u32 = 0x0101_031f;
    pub const SCALE_X: u32 = 0x0101_0324;
    pub const SCALE_Y: u32 = 0x0101_0325;
    pub const ROTATION: u32 = 0x0101_0326;
    pub const VIEWPORT_WIDTH: u32 = 0x0101_0402;
    pub const VIEWPORT_HEIGHT: u32 = 0x0101_0403;
    pub const FILL_COLOR: u32 = 0x0101_0404;
    pub const PATH_DATA: u32 = 0x0101_0405;
    pub const STROKE_COLOR: u32 = 0x0101_0406;
    pub const STROKE_WIDTH: u32 = 0x0101_0407;
    pub const STROKE_LINE_CAP: u32 = 0x0101_040b;
    pub const STROKE_LINE_JOIN: u32 = 0x0101_040c;
    pub const TRANSLATE_X: u32 = 0x0101_045a;
    pub const TRANSLATE_Y: u32 = 0x0101_045b;
    pub const INSET: u32 = 0x0101_04b5;
    pub const STROKE_ALPHA: u32 = 0x0101_04cb;
    pub const FILL_ALPHA: u32 = 0x0101_04cc;
    pub const START_X: u32 = 0x0101_0510;
    pub const START_Y: u32 = 0x0101_0511;
    pub const END_X: u32 = 0x0101_0512;
    pub const END_Y: u32 = 0x0101_0513;
    pub const OFFSET: u32 = 0x0101_0514;
    pub const FILL_TYPE: u32 = 0x0101_051e;
}

fn u8_at(data: &[u8], at: usize) -> Option<u8> {
    data.get(at).copied()
}

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(at..at.checked_add(2)?)?.try_into().ok()?))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

/// One piece of a binary resource file: a kind, a header, and what follows it.
#[derive(Clone, Copy)]
struct Chunk<'a> {
    kind: u16,
    header: usize,
    data: &'a [u8],
}

/// The chunks that follow each other from `at` on. Ends at the first one that makes no sense.
fn chunks(data: &[u8], mut at: usize) -> impl Iterator<Item = Chunk<'_>> {
    std::iter::from_fn(move || {
        let (kind, header) = (u16_at(data, at)?, usize::from(u16_at(data, at + 2)?));
        let size = u32_at(data, at + 4)? as usize;
        if header < 8 || size < header {
            return None;
        }
        let chunk = Chunk { kind, header, data: data.get(at..at.checked_add(size)?)? };
        at += size;
        Some(chunk)
    })
}

/// A list of texts, of which most are never read.
#[derive(Clone, Copy)]
struct Strings<'a> {
    data: &'a [u8],
    count: usize,
    utf8: bool,
    start: usize,
}

impl<'a> Strings<'a> {
    const NONE: Strings<'static> = Strings { data: &[], count: 0, utf8: false, start: 0 };

    fn read(chunk: Chunk<'a>) -> Option<Strings<'a>> {
        let data = chunk.data;
        Some(Strings {
            data,
            count: u32_at(data, 8)? as usize,
            utf8: u32_at(data, 16)? & 0x100 != 0,
            start: u32_at(data, 20)? as usize,
        })
    }

    fn get(&self, index: u32) -> Option<String> {
        let index = index as usize;
        if index >= self.count {
            return None;
        }
        let at = self.start.checked_add(u32_at(self.data, 28 + index * 4)? as usize)?;
        if self.utf8 {
            // The length in letters, then in bytes; each one byte long, or two when the first says so.
            let long = |at: usize| Some(if u8_at(self.data, at)? & 0x80 == 0 { 1 } else { 2 });
            let bytes_at = at + long(at)?;
            let first = usize::from(u8_at(self.data, bytes_at)?);
            let length = if first & 0x80 == 0 { first } else { (first & 0x7f) << 8 | usize::from(u8_at(self.data, bytes_at + 1)?) };
            let from = bytes_at + long(bytes_at)?;
            // Two bytes cannot say more than half of MAX_TEXT.
            return Some(String::from_utf8_lossy(self.data.get(from..from.checked_add(length)?)?).into_owned());
        }
        let first = usize::from(u16_at(self.data, at)?);
        let (length, from) = if first & 0x8000 == 0 { (first, at + 2) } else { ((first & 0x7fff) << 16 | usize::from(u16_at(self.data, at + 2)?), at + 4) };
        if length > MAX_TEXT {
            return None;
        }
        let units = self.data.get(from..from.checked_add(length.checked_mul(2)?)?)?;
        Some(String::from_utf16_lossy(&units.chunks_exact(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]])).collect::<Vec<_>>()))
    }
}

/// What an attribute or a resource stands for.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    /// Another resource, by number.
    Reference(u32),
    Text(String),
    /// Alpha, red, green, blue.
    Color(u32),
    Number(f32),
    /// A share of the whole, 1 being all of it.
    Fraction(f32),
}

impl Value {
    fn read(kind: u8, data: u32, strings: &Strings<'_>) -> Option<Value> {
        // A length or a share: 24 bits of number, of which two bits say how many are behind the point.
        let complex = |data: u32| (data & 0xffff_ff00) as i32 as f32 / [256.0, 32_768.0, 8_388_608.0, 2_147_483_648.0][(data >> 4 & 3) as usize];
        Some(match kind {
            0x01 | 0x07 if data != 0 => Value::Reference(data),
            0x03 => Value::Text(strings.get(data)?),
            0x04 => Value::Number(f32::from_bits(data)),
            0x05 => Value::Number(complex(data)),
            0x06 => Value::Fraction(complex(data)),
            0x10..=0x12 => Value::Number(data as i32 as f32),
            0x1c..=0x1f => Value::Color(data),
            _ => return None,
        })
    }

    fn number(&self) -> Option<f32> {
        match self {
            Value::Number(number) | Value::Fraction(number) if number.is_finite() => Some(*number),
            _ => None,
        }
    }
}

/// An XML element out of an APK.
#[derive(Debug, Default)]
struct Node {
    name: String,
    /// By Android's number for it.
    attributes: Vec<(u32, Value)>,
    children: Vec<Node>,
}

impl Node {
    fn get(&self, attribute: u32) -> Option<&Value> {
        self.attributes.iter().find(|(id, _)| *id == attribute).map(|(_, value)| value)
    }

    fn number(&self, attribute: u32) -> Option<f32> {
        self.get(attribute)?.number()
    }

    fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|child| child.name == name)
    }

    fn named(&self, value: &str) -> bool {
        matches!(self.get(attr::NAME), Some(Value::Text(name)) if name == value)
    }
}

/// Reads Android's binary XML. `None` when it is not that, or damaged.
fn read_xml(data: &[u8]) -> Option<Node> {
    if u16_at(data, 0)? != 0x0003 {
        return None;
    }
    let (mut strings, mut numbers): (Strings<'_>, &[u8]) = (Strings::NONE, &[]);
    let mut open: Vec<Node> = Vec::new();
    let (mut count, mut texts) = (0, 0);
    for chunk in chunks(data, usize::from(u16_at(data, 2)?)) {
        match chunk.kind {
            0x0001 => strings = Strings::read(chunk)?,
            // Which number each of the first texts has, for those that are names of attributes.
            0x0180 => numbers = &chunk.data[chunk.header..],
            0x0102 => {
                count += 1;
                if open.len() >= MAX_NESTING || count > MAX_NODES {
                    return None;
                }
                let at = chunk.header;
                let mut node = Node { name: strings.get(u32_at(chunk.data, at + 4)?)?, ..Node::default() };
                texts += node.name.len();
                if texts > MAX_TEXTS {
                    return None;
                }
                let first = at + usize::from(u16_at(chunk.data, at + 8)?);
                let size = usize::from(u16_at(chunk.data, at + 10)?).max(20);
                for index in 0..usize::from(u16_at(chunk.data, at + 12)?) {
                    let at = first + index * size;
                    let (name, kind, value) = (u32_at(chunk.data, at + 4)?, u8_at(chunk.data, at + 15)?, u32_at(chunk.data, at + 16)?);
                    let Some(id) = u32_at(numbers, (name as usize).checked_mul(4)?) else { continue };
                    if let Some(value) = Value::read(kind, value, &strings) {
                        if let Value::Text(text) = &value {
                            texts += text.len();
                        }
                        // The same text can be used again and again, and is a copy each time.
                        if texts > MAX_TEXTS {
                            return None;
                        }
                        node.attributes.push((id, value));
                    }
                }
                open.push(node);
            }
            0x0103 => {
                let done = open.pop()?;
                match open.last_mut() {
                    Some(parent) => parent.children.push(done),
                    None => return Some(done),
                }
            }
            _ => {}
        }
    }
    None
}

/// Which screens and languages a version of a resource is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Config {
    language: [u8; 2],
    density: u16,
    night: bool,
}

/// For every density: a drawing, not a bitmap.
const ANY_DENSITY: u16 = 0xfffe;

/// One APK of an app: its table of resources, and how to read a file out of it.
pub struct Part<'a> {
    /// `resources.arsc`.
    pub table: &'a [u8],
    pub read: &'a dyn Fn(&str) -> Option<Vec<u8>>,
}

impl Part<'_> {
    /// Every version of a resource in this APK.
    fn versions(&self, id: u32) -> Vec<(Config, Value)> {
        self.search(id).unwrap_or_default()
    }

    fn search(&self, id: u32) -> Option<Vec<(Config, Value)>> {
        let (package, kind, entry) = (id >> 24, (id >> 16 & 0xff) as u8, (id & 0xffff) as usize);
        if u16_at(self.table, 0)? != 0x0002 {
            return None;
        }
        let mut strings = Strings::NONE;
        let mut found = Vec::new();
        for chunk in chunks(self.table, usize::from(u16_at(self.table, 2)?)) {
            match chunk.kind {
                0x0001 => strings = Strings::read(chunk)?,
                0x0200 if u32_at(chunk.data, 8)? == package => {
                    let versions = chunks(chunk.data, chunk.header).filter(|inner| inner.kind == 0x0201 && u8_at(inner.data, 8) == Some(kind));
                    found.extend(versions.filter_map(|version| Self::entry(version, entry, &strings)).take(MAX_VERSIONS - found.len()));
                }
                _ => {}
            }
        }
        Some(found)
    }

    /// Entry number `entry` of one version of a type, if it has it.
    fn entry(version: Chunk<'_>, entry: usize, strings: &Strings<'_>) -> Option<(Config, Value)> {
        let data = version.data;
        let (flags, count, start) = (u8_at(data, 9)?, u32_at(data, 12)? as usize, u32_at(data, 16)? as usize);
        let offset = if flags & 1 != 0 {
            // Only the entries there are, each with its number.
            let pairs = data.get(version.header..version.header.checked_add(count.checked_mul(4)?)?)?;
            let pair = pairs.chunks_exact(4).find(|pair| usize::from(u16::from_le_bytes([pair[0], pair[1]])) == entry)?;
            usize::from(u16::from_le_bytes([pair[2], pair[3]])) * 4
        } else if entry >= count {
            return None;
        } else if flags & 2 != 0 {
            let offset = u16_at(data, version.header + entry * 2)?;
            (offset != 0xffff).then_some(usize::from(offset) * 4)?
        } else {
            let offset = u32_at(data, version.header + entry * 4)?;
            (offset != 0xffff_ffff).then_some(offset as usize)?
        };
        let at = start.checked_add(offset)?;
        let entry_flags = u16_at(data, at + 2)?;
        let value = if entry_flags & 8 != 0 {
            Value::read((entry_flags >> 8) as u8, u32_at(data, at + 4)?, strings)?
        } else if entry_flags & 1 != 0 {
            // A style or a list: nothing an icon or a name is made of.
            return None;
        } else {
            let value = at + usize::from(u16_at(data, at)?);
            Value::read(u8_at(data, value + 3)?, u32_at(data, value + 4)?, strings)?
        };
        // The configuration can be shorter than today's: what it does not say, it does not ask for.
        let config = 20;
        let size = u32_at(data, config)? as usize;
        let within = |at: usize| at < size;
        let config = Config {
            language: if within(9) { [u8_at(data, config + 8)?, u8_at(data, config + 9)?] } else { [0; 2] },
            density: if within(15) { u16_at(data, config + 14)? } else { 0 },
            night: within(29) && u8_at(data, config + 29)? & 0x30 == 0x20,
        };
        Some((config, value))
    }
}

/// An app's name and picture.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppFace {
    pub label: Option<String>,
    /// An SVG document, 72 units each way.
    pub icon: Option<String>,
}

/// Reads an app's name and picture from its `AndroidManifest.xml` and the APKs it came in, base
/// first. As a launcher does, it takes those of the screen the app opens with, if that has its own.
pub fn read_face(manifest: &[u8], parts: &[Part<'_>]) -> AppFace {
    let Some(manifest) = read_xml(manifest) else { return AppFace::default() };
    let Some(application) = manifest.child("application") else { return AppFace::default() };
    let opens = |activity: &&Node| {
        matches!(activity.name.as_str(), "activity" | "activity-alias")
            && activity.number(attr::ENABLED) != Some(0.0)
            && activity.children.iter().any(|filter| {
                filter.name == "intent-filter"
                    && filter.children.iter().any(|child| child.named("android.intent.action.MAIN"))
                    && filter.children.iter().any(|child| child.named("android.intent.category.LAUNCHER"))
            })
    };
    let first = application.children.iter().find(opens);
    let own = |attribute: u32| first.into_iter().chain([application]).filter_map(move |node| node.get(attribute));
    let painter = || Painter { parts, svg: String::new(), ids: 0, clips: 0, work: Cell::new(MAX_WORK) };
    AppFace {
        label: own(attr::LABEL).find_map(|value| painter().words(value, 0)).filter(|label| !label.is_empty()),
        icon: own(attr::ICON).find_map(|value| painter().icon(value)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Area {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

/// How the inside or the edge of a shape is painted.
enum Paint {
    Solid(u32),
    /// A gradient, by its name in the SVG.
    Named(String),
}

struct Painter<'a> {
    parts: &'a [Part<'a>],
    svg: String,
    ids: usize,
    /// How many shapes cut what is drawn now.
    clips: usize,
    /// How much more may be done: see [`MAX_WORK`].
    work: Cell<u32>,
}

/// The visible part of an icon, in Android's own units, and how round its corners are here.
const SIZE: f32 = 72.0;
const ROUND: f32 = 16.0;

impl Painter<'_> {
    /// Whether there is room for this much more work.
    fn may(&self, work: u32) -> bool {
        self.work.set(self.work.get().saturating_sub(work));
        self.work.get() > 0
    }

    /// A file out of one of the APKs.
    fn file(&self, part: usize, path: &str) -> Option<Vec<u8>> {
        if !self.may(FILE) {
            return None;
        }
        (self.parts.get(part)?.read)(path)
    }

    /// The versions of a resource in all APKs, each with the APK it is from.
    fn versions(&self, id: u32) -> Vec<(usize, Config, Value)> {
        if !self.may(LOOKUP) {
            return Vec::new();
        }
        self.parts.iter().enumerate().flat_map(|(part, apk)| apk.versions(id).into_iter().map(move |(config, value)| (part, config, value))).collect()
    }

    /// A text: English where there is one, otherwise the app's own language.
    fn words(&self, value: &Value, depth: usize) -> Option<String> {
        match value {
            Value::Text(text) => {
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                Some(text.chars().filter(|c| !c.is_control()).take(80).collect())
            }
            Value::Reference(id) if depth < MAX_DEPTH => {
                let mut versions = self.versions(*id);
                versions.sort_by_key(|(_, config, _)| match &config.language {
                    b"en" => 0,
                    [0, 0] => 1,
                    _ => 2,
                });
                versions.iter().find_map(|(_, _, value)| self.words(value, depth + 1))
            }
            _ => None,
        }
    }

    /// The versions of a picture, the best first: a drawing, then bitmaps from the sharpest down.
    fn pictures(&self, id: u32) -> Vec<(usize, Value)> {
        let mut versions = self.versions(id);
        versions.sort_by_key(|(_, config, _)| {
            let sharp = match config.density {
                ANY_DENSITY => u16::MAX,
                // "Do not scale": used for photos of a fixed size.
                0xffff => 1,
                // Without a word about it, a file is for the first phones' 160 dots an inch.
                0 => 160,
                density => density,
            };
            (config.night, std::cmp::Reverse(sharp))
        });
        versions.into_iter().map(|(part, _, value)| (part, value)).collect()
    }

    fn icon(mut self, value: &Value) -> Option<String> {
        let whole = Area { x: 0.0, y: 0.0, width: SIZE, height: SIZE };
        if !self.draw(0, value, whole, 0) || self.svg.len() > MAX_SVG || !self.may(1) {
            return None;
        }
        Some(format!("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{SIZE}\" height=\"{SIZE}\" viewBox=\"0 0 {SIZE} {SIZE}\">{}</svg>", self.svg))
    }

    fn id(&mut self) -> String {
        self.ids += 1;
        format!("p{}", self.ids)
    }

    /// Draws `value` over `area`. False when there is nothing in it that can be drawn, and then
    /// nothing has been.
    fn draw(&mut self, part: usize, value: &Value, area: Area, depth: usize) -> bool {
        if depth > MAX_DEPTH || self.svg.len() > MAX_SVG {
            return false;
        }
        match value {
            Value::Color(color) => {
                self.fill(area, &Paint::Solid(*color));
                true
            }
            Value::Text(path) => self.draw_file(part, path, area, depth),
            Value::Reference(id) => match system_color(*id) {
                Some(color) => self.draw(part, &Value::Color(color), area, depth + 1),
                None => self.pictures(*id).iter().any(|(part, value)| self.draw(*part, value, area, depth + 1)),
            },
            _ => false,
        }
    }

    fn draw_file(&mut self, part: usize, path: &str, area: Area, depth: usize) -> bool {
        let Some(bytes) = self.file(part, path) else { return false };
        if let Some(node) = read_xml(&bytes) {
            return self.draw_node(part, &node, area, depth + 1);
        }
        let Some((kind, wide, high)) = bitmap(&bytes) else { return false };
        // Unpacked, a small file can fill all of this PC's memory.
        if !(1..=MAX_PIXELS).contains(&wide) || !(1..=MAX_PIXELS).contains(&high) || bytes.len() > MAX_SVG / 2 {
            return false;
        }
        let Area { x, y, width, height } = area;
        let _ = write!(self.svg, "<image x=\"{x}\" y=\"{y}\" width=\"{width}\" height=\"{height}\" href=\"data:image/{kind};base64,{}\"/>", base64(&bytes));
        true
    }

    /// Draws one of the elements that Android makes a picture from.
    fn draw_node(&mut self, part: usize, node: &Node, area: Area, depth: usize) -> bool {
        if depth > MAX_DEPTH || !self.may(1) {
            return false;
        }
        match node.name.as_str() {
            "adaptive-icon" => {
                // Its layers are half as large again as what shows of them, so that they can slide.
                let layer = Area { x: area.x - area.width / 4.0, y: area.y - area.height / 4.0, width: area.width * 1.5, height: area.height * 1.5 };
                let clip = self.id();
                let Area { x, y, width, height } = area;
                let start = self.svg.len();
                let _ = write!(self.svg, "<clipPath id=\"{clip}\"><rect x=\"{x}\" y=\"{y}\" width=\"{width}\" height=\"{height}\" rx=\"{ROUND}\"/></clipPath><g clip-path=\"url(#{clip})\">");
                if let Some(background) = node.child("background") {
                    self.draw_inside(part, background, layer, depth);
                }
                let front = node.child("foreground").is_some_and(|layer_node| self.draw_inside(part, layer_node, layer, depth));
                self.svg.push_str("</g>");
                // A plain square of colour is no icon: an older one of the same app says more.
                if !front {
                    self.svg.truncate(start);
                }
                front
            }
            "vector" => self.draw_vector(part, node, area, depth),
            "shape" => self.draw_shape(part, node, area),
            "color" => node.get(attr::COLOR).cloned().is_some_and(|color| self.draw(part, &color, area, depth + 1)),
            "bitmap" | "nine-patch" => node.get(attr::SRC).cloned().is_some_and(|picture| self.draw(part, &picture, area, depth + 1)),
            "inset" => {
                let all = node.get(attr::INSET);
                let side = |attribute: u32, whole: f32| match node.get(attribute).or(all) {
                    Some(Value::Fraction(share)) => share * whole,
                    // Lengths are on Android's 108 for a whole layer.
                    Some(Value::Number(length)) => length * whole / 108.0,
                    _ => 0.0,
                };
                let (left, top) = (side(attr::INSET_LEFT, area.width), side(attr::INSET_TOP, area.height));
                let (right, bottom) = (side(attr::INSET_RIGHT, area.width), side(attr::INSET_BOTTOM, area.height));
                let inner = Area { x: area.x + left, y: area.y + top, width: area.width - left - right, height: area.height - top - bottom };
                inner.width > 0.0 && inner.height > 0.0 && self.draw_inside(part, node, inner, depth)
            }
            "layer-list" => {
                let mut drawn = false;
                for item in node.children.iter().filter(|child| child.name == "item") {
                    let side = |attribute: u32, whole: f32| item.number(attribute).unwrap_or(0.0) * whole / 108.0;
                    let (left, top) = (side(attr::LEFT, area.width), side(attr::TOP, area.height));
                    let (right, bottom) = (side(attr::RIGHT, area.width), side(attr::BOTTOM, area.height));
                    let inner = Area { x: area.x + left, y: area.y + top, width: area.width - left - right, height: area.height - top - bottom };
                    drawn |= inner.width > 0.0 && inner.height > 0.0 && self.draw_inside(part, item, inner, depth);
                }
                drawn
            }
            // Of pictures that depend on a state, the one for no state in particular, which comes last.
            "selector" | "level-list" | "animation-list" | "transition" => {
                node.children.iter().rev().filter(|child| child.name == "item").any(|item| self.draw_inside(part, item, area, depth))
            }
            "ripple" | "rotate" | "scale" | "clip" | "animated-vector" | "animated-rotate" => self.draw_inside(part, node, area, depth),
            _ => false,
        }
    }

    /// What an element holds: the drawing it names, or the one written inside it.
    fn draw_inside(&mut self, part: usize, node: &Node, area: Area, depth: usize) -> bool {
        match node.get(attr::DRAWABLE).cloned() {
            Some(value) => self.draw(part, &value, area, depth + 1),
            None => node.children.iter().any(|child| match child.name.as_str() {
                "item" => self.draw_inside(part, child, area, depth + 1),
                _ => self.draw_node(part, child, area, depth + 1),
            }),
        }
    }

    fn fill(&mut self, Area { x, y, width, height }: Area, paint: &Paint) {
        let paint = painted("fill", Some(paint), 1.0);
        let _ = write!(self.svg, "<rect x=\"{x}\" y=\"{y}\" width=\"{width}\" height=\"{height}\"{paint}/>");
    }

    fn draw_shape(&mut self, part: usize, node: &Node, area: Area) -> bool {
        let paint = match (node.child("gradient"), node.child("solid")) {
            (Some(gradient), _) => self.shape_gradient(part, gradient, area),
            (None, Some(solid)) => solid.get(attr::COLOR).cloned().and_then(|color| self.color(part, &color, 0)).map(Paint::Solid),
            _ => None,
        };
        let Some(paint) = paint else { return false };
        // 1 is an ellipse; what is left is drawn as the rectangle that most are.
        if node.number(attr::SHAPE) == Some(1.0) {
            let paint = painted("fill", Some(&paint), 1.0);
            let (rx, ry) = (area.width / 2.0, area.height / 2.0);
            let _ = write!(self.svg, "<ellipse cx=\"{}\" cy=\"{}\" rx=\"{rx}\" ry=\"{ry}\"{paint}/>", area.x + rx, area.y + ry);
        } else {
            self.fill(area, &paint);
        }
        true
    }

    /// The gradient of a `<shape>`: over the whole of it, at an angle.
    fn shape_gradient(&mut self, part: usize, node: &Node, area: Area) -> Option<Paint> {
        let stops = self.stops(part, node);
        if stops.is_empty() {
            return None;
        }
        let id = self.id();
        let (cx, cy) = (area.x + area.width / 2.0, area.y + area.height / 2.0);
        if node.number(attr::TYPE) == Some(1.0) {
            let radius = match node.get(attr::GRADIENT_RADIUS) {
                Some(Value::Fraction(share)) => share * area.width.min(area.height),
                Some(Value::Number(length)) => length * area.width / 108.0,
                _ => area.width / 2.0,
            };
            let _ = write!(self.svg, "<radialGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" cx=\"{cx}\" cy=\"{cy}\" r=\"{}\">{stops}</radialGradient>", radius.max(0.01));
        } else {
            // From left to right, turned against the clock.
            let angle = node.number(attr::ANGLE).unwrap_or(0.0).to_radians();
            let (dx, dy) = (angle.cos() * area.width / 2.0, -angle.sin() * area.height / 2.0);
            let _ = write!(
                self.svg,
                "<linearGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\">{stops}</linearGradient>",
                cx - dx, cy - dy, cx + dx, cy + dy
            );
        }
        Some(Paint::Named(id))
    }

    /// The colours along a gradient, as SVG.
    fn stops(&self, part: usize, node: &Node) -> String {
        let mut stops: Vec<(f32, u32)> = Vec::new();
        let color = |value: Option<&Value>| value.and_then(|value| self.color(part, value, 0));
        for item in node.children.iter().filter(|child| child.name == "item") {
            if let Some(found) = color(item.get(attr::COLOR)) {
                stops.push((item.number(attr::OFFSET).unwrap_or(0.0), found));
            }
        }
        if stops.is_empty() {
            for (at, attribute) in [(0.0, attr::START_COLOR), (0.5, attr::CENTER_COLOR), (1.0, attr::END_COLOR)] {
                stops.extend(color(node.get(attribute)).map(|found| (at, found)));
            }
        }
        stops.iter().fold(String::new(), |mut svg, (at, color)| {
            let _ = write!(svg, "<stop offset=\"{at}\" stop-color=\"#{:06x}\" stop-opacity=\"{}\"/>", color & 0xff_ffff, opacity(*color));
            svg
        })
    }

    /// The colour a value stands for in the end.
    fn color(&self, part: usize, value: &Value, depth: usize) -> Option<u32> {
        match value {
            Value::Color(color) => Some(*color),
            Value::Reference(id) if depth < MAX_DEPTH => {
                system_color(*id).or_else(|| self.pictures(*id).iter().find_map(|(part, value)| self.color(*part, value, depth + 1)))
            }
            // A list of colours for different states: the last one is for none in particular.
            Value::Text(path) if depth < MAX_DEPTH => {
                let node = read_xml(&self.file(part, path)?)?;
                match node.name.as_str() {
                    "selector" => node.children.iter().rev().find_map(|item| self.color(part, item.get(attr::COLOR)?, depth + 1)),
                    "gradient" => self.color(part, node.get(attr::START_COLOR).or_else(|| node.children.first()?.get(attr::COLOR))?, depth + 1),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// What a path is painted with: a colour, or a gradient from a file of its own.
    fn paint(&mut self, part: usize, value: &Value) -> Option<Paint> {
        if let Value::Reference(id) = value {
            let gradient = self.pictures(*id).into_iter().find_map(|(part, value)| match value {
                Value::Text(path) => read_xml(&self.file(part, &path)?).filter(|node| node.name == "gradient").map(|node| (part, node)),
                _ => None,
            });
            if let Some((part, node)) = gradient {
                return self.path_gradient(part, &node);
            }
        }
        self.color(part, value, 0).map(Paint::Solid)
    }

    /// A `<gradient>` a path is painted with, placed by the path's own coordinates.
    fn path_gradient(&mut self, part: usize, node: &Node) -> Option<Paint> {
        let stops = self.stops(part, node);
        let place = |attribute: u32| node.number(attribute).unwrap_or(0.0);
        match node.number(attr::TYPE).unwrap_or(0.0) as i32 {
            0 if !stops.is_empty() => {
                let id = self.id();
                let _ = write!(
                    self.svg,
                    "<linearGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\">{stops}</linearGradient>",
                    place(attr::START_X), place(attr::START_Y), place(attr::END_X), place(attr::END_Y)
                );
                Some(Paint::Named(id))
            }
            1 if !stops.is_empty() => {
                let id = self.id();
                let _ = write!(
                    self.svg,
                    "<radialGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" cx=\"{}\" cy=\"{}\" r=\"{}\">{stops}</radialGradient>",
                    place(attr::CENTER_X), place(attr::CENTER_Y), place(attr::GRADIENT_RADIUS).max(0.01)
                );
                Some(Paint::Named(id))
            }
            // A sweep around a point, which SVG has not: its first colour.
            _ => {
                let first = node.get(attr::START_COLOR).or_else(|| node.children.first()?.get(attr::COLOR))?;
                self.color(part, first, 0).map(Paint::Solid)
            }
        }
    }

    fn draw_vector(&mut self, part: usize, node: &Node, area: Area, depth: usize) -> bool {
        let (Some(width), Some(height)) = (node.number(attr::VIEWPORT_WIDTH), node.number(attr::VIEWPORT_HEIGHT)) else { return false };
        if width <= 0.0 || height <= 0.0 {
            return false;
        }
        let tint = node.get(attr::TINT).cloned().and_then(|tint| self.color(part, &tint, 0));
        let start = self.svg.len();
        let _ = write!(
            self.svg,
            "<svg x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" viewBox=\"0 0 {width} {height}\" preserveAspectRatio=\"none\"><g opacity=\"{}\">",
            area.x, area.y, area.width, area.height, node.number(attr::ALPHA).unwrap_or(1.0).clamp(0.0, 1.0)
        );
        let drawn = self.draw_paths(part, &node.children, tint, depth);
        self.svg.push_str("</g></svg>");
        if !drawn {
            self.svg.truncate(start);
        }
        drawn
    }

    fn draw_paths(&mut self, part: usize, nodes: &[Node], tint: Option<u32>, depth: usize) -> bool {
        let (mut drawn, mut clips) = (false, 0);
        if depth > MAX_NESTING {
            return false;
        }
        for node in nodes {
            if self.svg.len() > MAX_SVG || !self.may(1) {
                break;
            }
            match node.name.as_str() {
                "group" => {
                    let number = |attribute: u32, otherwise: f32| node.number(attribute).unwrap_or(otherwise);
                    let (px, py) = (number(attr::PIVOT_X, 0.0), number(attr::PIVOT_Y, 0.0));
                    let _ = write!(
                        self.svg,
                        "<g transform=\"translate({} {}) rotate({}) scale({} {}) translate({} {})\">",
                        number(attr::TRANSLATE_X, 0.0) + px, number(attr::TRANSLATE_Y, 0.0) + py, number(attr::ROTATION, 0.0),
                        number(attr::SCALE_X, 1.0), number(attr::SCALE_Y, 1.0), -px, -py
                    );
                    drawn |= self.draw_paths(part, &node.children, tint, depth + 1);
                    self.svg.push_str("</g>");
                }
                // It cuts everything after it in the same group.
                "clip-path" => {
                    if let Some(path) = path_data(node).filter(|_| self.clips < MAX_CLIPS) {
                        let id = self.id();
                        let _ = write!(self.svg, "<clipPath id=\"{id}\"><path d=\"{path}\"/></clipPath><g clip-path=\"url(#{id})\">");
                        clips += 1;
                        self.clips += 1;
                    }
                }
                "path" => {
                    let Some(path) = path_data(node) else { continue };
                    let mut painted_with = |attribute: u32| match (node.get(attribute).cloned(), tint) {
                        // A tint keeps only how much there is of each colour.
                        (Some(value), Some(tint)) => self.color(part, &value, 0).map(|color| Paint::Solid(color & 0xff00_0000 | tint & 0xff_ffff)),
                        (Some(value), None) => self.paint(part, &value),
                        (None, _) => None,
                    };
                    let (fill, stroke) = (painted_with(attr::FILL_COLOR), painted_with(attr::STROKE_COLOR));
                    if fill.is_none() && stroke.is_none() {
                        continue;
                    }
                    let fill = painted("fill", fill.as_ref(), node.number(attr::FILL_ALPHA).unwrap_or(1.0));
                    let rule = if node.number(attr::FILL_TYPE) == Some(1.0) { " fill-rule=\"evenodd\"" } else { "" };
                    let _ = write!(self.svg, "<path d=\"{path}\"{fill}{rule}");
                    if let Some(stroke) = &stroke {
                        let stroke = painted("stroke", Some(stroke), node.number(attr::STROKE_ALPHA).unwrap_or(1.0));
                        let choose = |attribute: u32, names: [&'static str; 3]| names[(node.number(attribute).unwrap_or(0.0) as usize).min(2)];
                        let _ = write!(
                            self.svg,
                            "{stroke} stroke-width=\"{}\" stroke-linecap=\"{}\" stroke-linejoin=\"{}\"",
                            node.number(attr::STROKE_WIDTH).unwrap_or(0.0).max(0.0),
                            choose(attr::STROKE_LINE_CAP, ["butt", "round", "square"]),
                            choose(attr::STROKE_LINE_JOIN, ["miter", "round", "bevel"])
                        );
                    }
                    self.svg.push_str("/>");
                    drawn = true;
                }
                _ => {}
            }
        }
        for _ in 0..clips {
            self.svg.push_str("</g>");
        }
        self.clips -= clips;
        drawn
    }
}

/// The path of a drawing. Android writes it as SVG does; anything SVG has no use for is dropped, so
/// that nothing in it can end the attribute it is put into.
fn path_data(node: &Node) -> Option<String> {
    let Some(Value::Text(path)) = node.get(attr::PATH_DATA) else { return None };
    let path: String = path.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ',' | '-' | '+' | ' ')).collect();
    (!path.is_empty()).then_some(path)
}

/// What kind of bitmap a file is, and how many pixels wide and high it says it is.
fn bitmap(bytes: &[u8]) -> Option<(&'static str, u32, u32)> {
    if bytes.starts_with(b"\x89PNG") {
        let size = |at: usize| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
        return Some(("png", size(16)?, size(20)?));
    }
    if !bytes.starts_with(b"RIFF") || bytes.get(8..12)? != b"WEBP" {
        return None;
    }
    let (wide, high) = match bytes.get(12..16)? {
        b"VP8 " => (u32::from(u16_at(bytes, 26)? & 0x3fff), u32::from(u16_at(bytes, 28)? & 0x3fff)),
        b"VP8L" => {
            let both = u32_at(bytes, 21)?;
            ((both & 0x3fff) + 1, (both >> 14 & 0x3fff) + 1)
        }
        b"VP8X" => ((u32_at(bytes, 24)? & 0xff_ffff) + 1, (u32_at(bytes, 26)? >> 8) + 1),
        _ => return None,
    };
    Some(("webp", wide, high))
}

fn opacity(color: u32) -> f32 {
    (color >> 24) as f32 / 255.0
}

/// ` fill="..." fill-opacity="..."`, or the same for the edge.
fn painted(what: &str, paint: Option<&Paint>, alpha: f32) -> String {
    let alpha = alpha.clamp(0.0, 1.0);
    match paint {
        None => format!(" {what}=\"none\""),
        Some(Paint::Solid(color)) => format!(" {what}=\"#{:06x}\" {what}-opacity=\"{}\"", color & 0xff_ffff, opacity(*color) * alpha),
        Some(Paint::Named(id)) => format!(" {what}=\"url(#{id})\" {what}-opacity=\"{alpha}\""),
    }
}

/// The few colours that are Android's own and that icons really use.
fn system_color(id: u32) -> Option<u32> {
    match id {
        0x0106_0000 => Some(0xffaa_aaaa),
        0x0106_000b => Some(0xffff_ffff),
        0x0106_000c => Some(0xff00_0000),
        0x0106_000d => Some(0),
        _ => None,
    }
}

fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for three in bytes.chunks(3) {
        let all = u32::from(three[0]) << 16 | u32::from(*three.get(1).unwrap_or(&0)) << 8 | u32::from(*three.get(2).unwrap_or(&0));
        for place in 0..4 {
            text.push(if place <= three.len() { char::from(LETTERS[(all >> (18 - 6 * place) & 63) as usize]) } else { '=' });
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(texts: &[&str], utf8: bool) -> Vec<u8> {
        let (mut offsets, mut data) = (Vec::new(), Vec::new());
        for text in texts {
            offsets.extend((data.len() as u32).to_le_bytes());
            if utf8 {
                data.extend([text.chars().count() as u8, text.len() as u8]);
                data.extend(text.as_bytes());
                data.push(0);
            } else {
                let units: Vec<u16> = text.encode_utf16().collect();
                data.extend((units.len() as u16).to_le_bytes());
                units.iter().for_each(|unit| data.extend(unit.to_le_bytes()));
                data.extend([0, 0]);
            }
        }
        while data.len() % 4 != 0 {
            data.push(0);
        }
        let mut body = Vec::new();
        for word in [texts.len() as u32, 0, if utf8 { 0x100 } else { 0 }, 28 + offsets.len() as u32, 0] {
            body.extend(word.to_le_bytes());
        }
        body.extend(offsets);
        body.extend(data);
        chunk(0x0001, 28, &body)
    }

    /// A chunk whose header is `header` bytes long, the first 8 of which are made here.
    fn chunk(kind: u16, header: u16, rest: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(kind.to_le_bytes());
        out.extend(header.to_le_bytes());
        out.extend((8 + rest.len() as u32).to_le_bytes());
        out.extend(rest);
        out
    }

    #[derive(Clone, Copy)]
    enum V {
        Text(&'static str),
        Ref(u32),
        Color(u32),
        Float(f32),
    }

    struct E(&'static str, Vec<(u32, V)>, Vec<E>);

    /// Android's binary XML, the way `aapt2` writes it.
    fn xml(root: &E) -> Vec<u8> {
        fn collect(node: &E, ids: &mut Vec<u32>, texts: &mut Vec<&'static str>) {
            texts.push(node.0);
            for (id, value) in &node.1 {
                if !ids.contains(id) {
                    ids.push(*id);
                }
                if let V::Text(text) = value {
                    texts.push(text);
                }
            }
            node.2.iter().for_each(|child| collect(child, ids, texts));
        }
        let (mut ids, mut texts) = (Vec::new(), Vec::new());
        collect(root, &mut ids, &mut texts);
        // The names of the attributes come first, here left out as some tools do.
        let mut all = vec![""; ids.len()];
        all.extend(&texts);
        let find = |text: &str| all.iter().skip(ids.len()).position(|known| *known == text).unwrap() as u32 + ids.len() as u32;
        fn write(node: &E, ids: &[u32], find: &dyn Fn(&str) -> u32, out: &mut Vec<u8>) {
            let mut body = Vec::new();
            for word in [1, u32::MAX, u32::MAX, find(node.0)] {
                body.extend(word.to_le_bytes());
            }
            for half in [20u16, 20, node.1.len() as u16, 0, 0, 0] {
                body.extend(half.to_le_bytes());
            }
            for (id, value) in &node.1 {
                let (kind, data) = match value {
                    V::Text(text) => (0x03u8, find(text)),
                    V::Ref(id) => (0x01, *id),
                    V::Color(color) => (0x1c, *color),
                    V::Float(number) => (0x04, number.to_bits()),
                };
                for word in [u32::MAX, ids.iter().position(|known| known == id).unwrap() as u32, u32::MAX] {
                    body.extend(word.to_le_bytes());
                }
                body.extend([8, 0, 0, kind]);
                body.extend(data.to_le_bytes());
            }
            out.extend(chunk(0x0102, 16, &body));
            node.2.iter().for_each(|child| write(child, ids, find, out));
            let end: Vec<u8> = [1, u32::MAX, u32::MAX, find(node.0)].iter().flat_map(|word| word.to_le_bytes()).collect();
            out.extend(chunk(0x0103, 16, &end));
        }
        let mut body = pool(&all, all.iter().all(|text| text.len() < 128));
        body.extend(chunk(0x0180, 8, &ids.iter().flat_map(|id| id.to_le_bytes()).collect::<Vec<_>>()));
        write(root, &ids, &find, &mut body);
        chunk(0x0003, 8, &body)
    }

    /// One version of a resource: its number, language, density, and what it is.
    type Version = (u32, &'static str, u16, V);

    /// `resources.arsc` with these versions, each in a table of its own, written in one of the three ways.
    fn table(versions: &[Version], sparse: bool, compact: bool) -> Vec<u8> {
        let texts: Vec<&str> = versions.iter().filter_map(|(.., value)| if let V::Text(text) = value { Some(*text) } else { None }).collect();
        let mut package = Vec::new();
        package.extend(0x7fu32.to_le_bytes());
        package.resize(4 + 256 + 20, 0);
        for (id, language, density, value) in versions {
            let (kind, data) = match value {
                V::Text(text) => (0x03u8, texts.iter().position(|known| known == text).unwrap() as u32),
                V::Ref(id) => (0x01, *id),
                V::Color(color) => (0x1c, *color),
                V::Float(number) => (0x04, number.to_bits()),
            };
            let entry = (id & 0xffff) as u16;
            let mut config = vec![0u8; 48];
            config[0] = 48;
            config[8..8 + language.len()].copy_from_slice(language.as_bytes());
            config[14..16].copy_from_slice(&density.to_le_bytes());
            let offsets: Vec<u8> = if sparse {
                [entry.to_le_bytes(), [0, 0]].concat()
            } else {
                (0..=entry).flat_map(|at| if at == entry { 0u32 } else { u32::MAX }.to_le_bytes()).collect()
            };
            let count = if sparse { 1 } else { u32::from(entry) + 1 };
            let mut body = vec![(id >> 16) as u8, u8::from(sparse), 0, 0];
            body.extend(count.to_le_bytes());
            body.extend((20 + 48 + offsets.len() as u32).to_le_bytes());
            body.extend(config);
            body.extend(offsets);
            if compact {
                body.extend([0, 0, 8, kind]);
            } else {
                body.extend([8, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, kind]);
            }
            body.extend(data.to_le_bytes());
            package.extend(chunk(0x0201, 68, &body));
        }
        let mut body = 1u32.to_le_bytes().to_vec();
        body.extend(pool(&texts, false));
        body.extend(chunk(0x0200, 288, &package));
        chunk(0x0002, 12, &body)
    }

    const LAUNCHER: [&str; 2] = ["android.intent.action.MAIN", "android.intent.category.LAUNCHER"];

    fn manifest(application: Vec<(u32, V)>, activity: Vec<(u32, V)>) -> Vec<u8> {
        let filter = E("intent-filter", vec![], vec![E("action", vec![(attr::NAME, V::Text(LAUNCHER[0]))], vec![]), E("category", vec![(attr::NAME, V::Text(LAUNCHER[1]))], vec![])]);
        xml(&E("manifest", vec![], vec![E("application", application, vec![E("activity", activity, vec![filter])])]))
    }

    fn vector(color: V) -> Vec<u8> {
        let path = E("path", vec![(attr::PATH_DATA, V::Text("M0,0h24v24h-24z\"/><script>")), (attr::FILL_COLOR, color)], vec![]);
        xml(&E("vector", vec![(attr::VIEWPORT_WIDTH, V::Float(24.0)), (attr::VIEWPORT_HEIGHT, V::Float(24.0))], vec![E("group", vec![(attr::ROTATION, V::Float(90.0))], vec![path])]))
    }

    fn png() -> Vec<u8> {
        b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x30\0\0\0\x20".to_vec()
    }

    #[test]
    fn a_bitmap_says_how_large_it_is_before_it_is_taken() {
        assert_eq!(bitmap(&png()), Some(("png", 48, 32)));
        let webp = |kind: &[u8; 4], rest: &[u8]| [b"RIFF\0\0\0\0WEBP", &kind[..], &[0; 4], rest].concat();
        assert_eq!(bitmap(&webp(b"VP8 ", &[0, 0, 0, 0x9d, 1, 0x2a, 192, 0, 144, 0])), Some(("webp", 192, 144)));
        assert_eq!(bitmap(&webp(b"VP8L", &[0x2f, 191, 192, 35, 0])), Some(("webp", 192, 144)));
        assert_eq!(bitmap(&webp(b"VP8X", &[0, 0, 0, 0, 191, 0, 0, 143, 0, 0])), Some(("webp", 192, 144)));
        assert_eq!(bitmap(b"GIF89a and more"), None);
    }

    #[test]
    fn the_name_is_the_english_one_and_the_drawing_wins_over_bitmaps() {
        for (sparse, compact) in [(false, false), (true, false), (false, true), (true, true)] {
            let table = table(
                &[
                    (0x7f01_0000, "", 0, V::Text("Zeszyt")),
                    (0x7f01_0000, "de", 0, V::Text("Heft")),
                    (0x7f01_0000, "en", 0, V::Text("  Note\nbook ")),
                    (0x7f02_0003, "", 640, V::Text("res/icon.png")),
                    (0x7f02_0003, "", ANY_DENSITY, V::Text("res/icon.xml")),
                    (0x7f02_0001, "", 0, V::Text("res/front.xml")),
                    (0x7f03_0000, "", 0, V::Color(0xff11_2233)),
                ],
                sparse,
                compact,
            );
            let icon = xml(&E("adaptive-icon", vec![], vec![E("background", vec![(attr::DRAWABLE, V::Ref(0x7f03_0000))], vec![]), E("foreground", vec![(attr::DRAWABLE, V::Ref(0x7f02_0001))], vec![])]));
            let read = |path: &str| match path {
                "res/icon.xml" => Some(icon.clone()),
                "res/front.xml" => Some(vector(V::Ref(0x0106_000b))),
                _ => None,
            };
            let manifest = manifest(vec![(attr::LABEL, V::Ref(0x7f01_0000)), (attr::ICON, V::Ref(0x7f02_0003))], vec![]);
            let face = read_face(&manifest, &[Part { table: &table, read: &read }]);
            assert_eq!(face.label.as_deref(), Some("Note book"), "sparse {sparse}, compact {compact}");
            let icon = face.icon.unwrap();
            assert!(icon.contains("fill=\"#112233\"") && icon.contains("fill=\"#ffffff\"") && icon.contains("rotate(90)"), "{icon}");
            assert!(icon.contains("d=\"M0,0h24v24h-24zscript\""), "nothing of the app's own can end the attribute: {icon}");
        }
    }

    #[test]
    fn the_screen_an_app_opens_with_goes_before_the_app_and_parts_are_searched_together() {
        let base = table(&[(0x7f01_0000, "", 0, V::Text("The app"))], false, false);
        let split = table(&[(0x7f02_0000, "", 160, V::Text("res/small.png")), (0x7f02_0000, "", 480, V::Text("res/large.png"))], false, false);
        let asked = std::cell::RefCell::new(Vec::new());
        let none = |_: &str| None;
        let read = |path: &str| {
            asked.borrow_mut().push(path.to_owned());
            Some(png())
        };
        let manifest = manifest(vec![(attr::LABEL, V::Ref(0x7f01_0000)), (attr::ICON, V::Ref(0x7f02_0000))], vec![(attr::LABEL, V::Text("The screen"))]);
        let face = read_face(&manifest, &[Part { table: &base, read: &none }, Part { table: &split, read: &read }]);
        assert_eq!(face.label.as_deref(), Some("The screen"));
        assert!(face.icon.unwrap().contains("href=\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAADAAAAAg\""));
        assert_eq!(*asked.borrow(), ["res/large.png"], "the sharpest one there is, and no other");
    }

    #[test]
    fn an_icon_that_cannot_be_drawn_gives_way_to_the_older_bitmap() {
        let table = table(&[(0x7f02_0000, "", ANY_DENSITY, V::Text("res/new.xml")), (0x7f02_0000, "", 320, V::Text("res/old.png"))], false, false);
        // Its front is a kind of picture nobody here knows, and refers to itself besides.
        let new = xml(&E("adaptive-icon", vec![], vec![E("background", vec![(attr::DRAWABLE, V::Color(0xffff_0000))], vec![]), E("foreground", vec![], vec![E("hologram", vec![], vec![])])]));
        let read = |path: &str| if path == "res/new.xml" { Some(new.clone()) } else { Some(png()) };
        let manifest = manifest(vec![(attr::ICON, V::Ref(0x7f02_0000))], vec![]);
        let icon = read_face(&manifest, &[Part { table: &table, read: &read }]).icon.unwrap();
        assert!(icon.contains("<image") && !icon.contains("ff0000"), "{icon}");
    }

    #[test]
    fn circles_and_damage_end_without_a_picture() {
        let table = table(&[(0x7f02_0000, "", 0, V::Ref(0x7f02_0001)), (0x7f02_0001, "", 0, V::Ref(0x7f02_0000))], false, false);
        let read = |_: &str| None;
        let good = manifest(vec![(attr::ICON, V::Ref(0x7f02_0000)), (attr::LABEL, V::Ref(0x7f02_0000))], vec![]);
        assert_eq!(read_face(&good, &[Part { table: &table, read: &read }]), AppFace::default());
        // Cut off anywhere, or with any byte changed, nothing panics.
        for end in 0..good.len() {
            read_face(&good[..end], &[Part { table: &table[..end.min(table.len())], read: &read }]);
        }
        for at in 0..table.len().max(good.len()) {
            let (mut good, mut table) = (good.clone(), table.clone());
            for data in [&mut good, &mut table] {
                if let Some(byte) = data.get_mut(at) {
                    *byte ^= 0xff;
                }
            }
            read_face(&good, &[Part { table: &table, read: &read }]);
        }
    }

    #[test]
    fn resources_that_name_each_other_many_times_over_come_to_an_end() {
        // Followed to the end, each of the two would be asked for 30 to the power of 12 times.
        let mut versions = vec![(0x7f02_0000, "", 0, V::Text("res/again.xml")); 30];
        versions.extend([(0x7f01_0000, "", 0, V::Ref(0x7f01_0000)); 30]);
        let table = table(&versions, false, false);
        let layer = || E("item", vec![(attr::DRAWABLE, V::Ref(0x7f02_0000))], vec![]);
        let again = xml(&E("layer-list", vec![], vec![layer(), layer(), layer()]));
        let asked = Cell::new(0);
        let read = |_: &str| {
            asked.set(asked.get() + 1);
            Some(again.clone())
        };
        let manifest = manifest(vec![(attr::ICON, V::Ref(0x7f02_0000)), (attr::LABEL, V::Ref(0x7f01_0000))], vec![]);
        assert_eq!(read_face(&manifest, &[Part { table: &table, read: &read }]), AppFace::default());
        assert!((1..=MAX_WORK / FILE).contains(&asked.get()), "{}", asked.get());
    }

    #[test]
    fn shapes_that_cut_a_drawing_nest_it_only_so_deep() {
        let clip = || E("clip-path", vec![(attr::PATH_DATA, V::Text("M0,0h24v24h-24z"))], vec![]);
        let group = |inside: Vec<E>| E("group", vec![], (0..500).map(|_| clip()).chain(inside).collect());
        let path = E("path", vec![(attr::PATH_DATA, V::Text("M0,0h24v24h-24z")), (attr::FILL_COLOR, V::Color(0xff00_00ff))], vec![]);
        let size = vec![(attr::VIEWPORT_WIDTH, V::Float(24.0)), (attr::VIEWPORT_HEIGHT, V::Float(24.0))];
        let drawing = xml(&E("vector", size, vec![group(vec![group(vec![path])]), group(vec![])]));
        let table = table(&[(0x7f02_0000, "", 0, V::Text("res/icon.xml"))], false, false);
        let read = |_: &str| Some(drawing.clone());
        let manifest = manifest(vec![(attr::ICON, V::Ref(0x7f02_0000))], vec![]);
        let icon = read_face(&manifest, &[Part { table: &table, read: &read }]).icon.unwrap();
        assert_eq!(icon.matches("<g clip-path").count(), 2 * MAX_CLIPS, "all of them are over before the last group");
        assert_eq!(icon.matches("<g ").count(), icon.matches("</g>").count());
    }

    #[test]
    fn a_text_used_again_and_again_does_not_fill_the_memory() {
        let drawing = |long: usize, times: usize| {
            let path: &'static str = Box::leak("M0,0h24v24h-24".repeat(long).into_boxed_str());
            let paths = (0..times).map(|_| E("path", vec![(attr::PATH_DATA, V::Text(path)), (attr::FILL_COLOR, V::Color(0xff00_00ff))], vec![]));
            xml(&E("vector", vec![(attr::VIEWPORT_WIDTH, V::Float(24.0)), (attr::VIEWPORT_HEIGHT, V::Float(24.0))], paths.collect()))
        };
        assert_eq!(read_xml(&drawing(2_000, 20)).unwrap().children.len(), 20);
        assert!(read_xml(&drawing(2_000, 200)).is_none(), "more than all texts of a file may have");
        let name: &'static str = Box::leak("n".repeat(30_000).into_boxed_str());
        assert!(read_xml(&xml(&E("a", vec![], (0..200).map(|_| E(name, vec![], vec![])).collect()))).is_none(), "names count too");
        // Each file is small enough, and all of them together are not.
        let (table, once) = (table(&[(0x7f02_0000, "", 0, V::Text("res/large.xml"))], false, false), drawing(2_000, 100));
        let layers = (0..8).map(|_| E("item", vec![(attr::DRAWABLE, V::Text("res/part.xml"))], vec![])).collect();
        let all = xml(&E("layer-list", vec![], layers));
        let read = |path: &str| Some(if path == "res/large.xml" { all.clone() } else { once.clone() });
        let manifest = manifest(vec![(attr::ICON, V::Ref(0x7f02_0000))], vec![]);
        assert_eq!(read_face(&manifest, &[Part { table: &table, read: &read }]).icon, None);
    }

    #[test]
    fn base64_is_the_usual_one() {
        assert_eq!(["", "f", "fo", "foo", "foob"].map(|text| base64(text.as_bytes())), ["", "Zg==", "Zm8=", "Zm9v", "Zm9vYg=="]);
    }
}
