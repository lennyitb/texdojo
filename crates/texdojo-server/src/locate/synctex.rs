//! SyncTeX reading for page lookups: which pages a source line was typeset on.
//!
//! Only the forward direction (source line to page) is needed, and only to the page and
//! a rough height on it, so the parse keeps no tree: it indexes each line box by the
//! input lines of its word spaces as the box closes.
//!
//! Word-space (glue) records are the reliable carriers of input lines. In LuaLaTeX
//! output, kerns, most characters and math records carry the line where the page was
//! shipped out instead, so a lookup that trusted them would jump to the end of a
//! paragraph or page. The Lab 08 study measured 94% of words on the exact line using
//! glue only, against 58% for the synctex reference tool. Boxes stamped with a line
//! are the fallback, for lines that set no words (a figure's \includegraphics).
//! The editor's src/synctex/forward.ts does the same in the preview.

use std::collections::HashMap;

/// sp per big point: 65536 * 72.27 / 72.
const SP_PER_BP: f64 = 65781.76;

/// Where a line's material sits: a page and a vertical stretch in points from the top.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    pub page: u32,
    pub top: f64,
    pub bottom: f64,
}

/// A box stamped with a line, for the fallback; `area` picks the tightest one.
#[derive(Debug, Clone, Copy)]
struct BoxHit {
    hit: Hit,
    area: f64,
}

/// What a forward lookup found.
#[derive(Debug, Clone)]
pub struct Found {
    /// The line that matched: the asked line, or one nearby when it set nothing itself.
    pub line: u32,
    pub hits: Vec<Hit>,
    /// True when the match is a nearby line or a box rather than the line's own words.
    pub approximate: bool,
}

#[derive(Default)]
pub struct Index {
    /// Input tag -> path relative to the document root (or as written, outside it).
    inputs: Vec<(u32, String)>,
    glue: HashMap<(u32, u32), Vec<Hit>>,
    boxes: HashMap<(u32, u32), Vec<BoxHit>>,
    pub pages: u32,
}

/// An open box while parsing.
struct Open {
    hbox: bool,
    hit: Hit,
    /// Lines of the word spaces directly inside, deduplicated.
    glue_lines: Vec<(u32, u32)>,
}

/// TeX dojo builds see the document at /work: paths relative to the document root.
pub fn map_path(raw: &str) -> String {
    let mut p = raw.strip_prefix("/work/").unwrap_or(raw).to_string();
    while let Some(r) = p.strip_prefix("./") {
        p = r.to_string();
    }
    while p.contains("/./") {
        p = p.replace("/./", "/");
    }
    p
}

impl Index {
    pub fn parse(text: &str) -> Index {
        let mut ix = Index::default();
        let (mut unit, mut mag, mut yoff) = (1.0f64, 1000.0f64, 0.0f64);
        let mut scale = 1.0 / SP_PER_BP;
        let mut in_content = false;
        let mut page: Option<u32> = None;
        let mut stack: Vec<Open> = Vec::new();
        for ln in text.lines() {
            if ln.is_empty() {
                continue;
            }
            if let Some(rest) = ln.strip_prefix("Input:") {
                if let Some((tag, path)) = rest.split_once(':') {
                    if let Ok(tag) = tag.parse() {
                        ix.inputs.push((tag, map_path(path)));
                    }
                }
                continue;
            }
            if !in_content {
                if let Some(v) = ln.strip_prefix("Unit:") {
                    unit = v.trim().parse().unwrap_or(1.0);
                } else if let Some(v) = ln.strip_prefix("Magnification:") {
                    mag = v.trim().parse().unwrap_or(1000.0);
                } else if let Some(v) = ln.strip_prefix("Y Offset:") {
                    yoff = v.trim().parse().unwrap_or(0.0);
                } else if ln.starts_with("Content:") {
                    in_content = true;
                    scale = (mag / 1000.0) / SP_PER_BP;
                }
                continue;
            }
            if ln.starts_with("Postamble:") {
                break;
            }
            let c = ln.as_bytes()[0];
            match c {
                b'{' => {
                    let n = ln[1..].trim().parse().unwrap_or(0);
                    page = Some(n);
                    ix.pages = ix.pages.max(n);
                    stack.clear();
                }
                b'}' => {
                    page = None;
                    stack.clear();
                }
                b'[' | b'(' | b'v' | b'h' => {
                    let Some(p) = page else { continue };
                    let Some(f) = fields(ln) else { continue };
                    if f.len() < 7 {
                        continue;
                    }
                    let (tag, line) = (f[0] as u32, f[1] as u32);
                    let y = (f[3] * unit + yoff) * scale;
                    let (w, h, d) = (
                        f[4] * unit * scale,
                        f[5] * unit * scale,
                        f[6] * unit * scale,
                    );
                    let hit = Hit {
                        page: p,
                        top: y - h,
                        bottom: y + d,
                    };
                    if line > 0 {
                        ix.boxes.entry((tag, line)).or_default().push(BoxHit {
                            hit,
                            area: w.abs() * (h + d).abs(),
                        });
                    }
                    if c == b'[' || c == b'(' {
                        stack.push(Open {
                            hbox: c == b'(',
                            hit,
                            glue_lines: Vec::new(),
                        });
                    }
                }
                b']' | b')' => {
                    if let Some(o) = stack.pop() {
                        if o.hbox {
                            for k in o.glue_lines {
                                ix.glue.entry(k).or_default().push(o.hit);
                            }
                        }
                    }
                }
                b'g' => {
                    let Some(top) = stack.last_mut() else {
                        continue;
                    };
                    let Some(f) = fields(ln) else { continue };
                    if f.len() < 2 {
                        continue;
                    }
                    let k = (f[0] as u32, f[1] as u32);
                    if k.1 > 0 && !top.glue_lines.contains(&k) {
                        top.glue_lines.push(k);
                    }
                }
                _ => {}
            }
        }
        ix
    }

    /// The input tag of a document file: by exact path, then by a path ending in it
    /// (a build made elsewhere, like the test fixture, has absolute paths).
    pub fn tag(&self, path: &str) -> Option<u32> {
        if let Some((t, _)) = self.inputs.iter().find(|(_, p)| p == path) {
            return Some(*t);
        }
        let suffix = format!("/{path}");
        self.inputs
            .iter()
            .find(|(_, p)| p.ends_with(&suffix))
            .map(|(t, _)| *t)
    }

    /// Hits from the line's own word spaces, one per line box, in page order.
    pub fn exact(&self, tag: u32, line: u32) -> &[Hit] {
        self.glue
            .get(&(tag, line))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Looks for the line's words first, then lines nearby (blank lines and \begin lines
    /// set no words), downward first since a command line usually typesets what follows,
    /// then the tightest box stamped with the line or a neighbor.
    pub fn forward(&self, tag: u32, line: u32, max_distance: u32) -> Option<Found> {
        for d in 0..=max_distance {
            let cands: Vec<u32> = if d == 0 {
                vec![line]
            } else {
                [line.checked_add(d), line.checked_sub(d)]
                    .into_iter()
                    .flatten()
                    .collect()
            };
            for cand in cands {
                if cand == 0 {
                    continue;
                }
                let hits = self.exact(tag, cand);
                if !hits.is_empty() {
                    return Some(Found {
                        line: cand,
                        hits: hits.to_vec(),
                        approximate: d != 0,
                    });
                }
                if let Some(bs) = self.boxes.get(&(tag, cand)) {
                    // the smallest box: big vboxes stamped with a line are page bodies
                    if let Some(b) = bs.iter().min_by(|a, b| {
                        a.area
                            .partial_cmp(&b.area)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    }) {
                        return Some(Found {
                            line: cand,
                            hits: vec![b.hit],
                            approximate: true,
                        });
                    }
                }
            }
        }
        None
    }

    /// Every hit of the lines `from..=to`: their words, or failing that the forward
    /// lookup of the first line.
    pub fn range(&self, tag: u32, from: u32, to: u32) -> Option<Found> {
        let mut hits: Vec<Hit> = Vec::new();
        for l in from..=to.max(from) {
            hits.extend_from_slice(self.exact(tag, l));
        }
        if !hits.is_empty() {
            return Some(Found {
                line: from,
                hits,
                approximate: false,
            });
        }
        // nothing typeset in the range itself: boxes stamped inside it (a figure's image)
        let mut best: Option<BoxHit> = None;
        for l in from..=to.max(from) {
            for b in self.boxes.get(&(tag, l)).into_iter().flatten() {
                if best.map(|x| b.area < x.area).unwrap_or(true) {
                    best = Some(*b);
                }
            }
        }
        if let Some(b) = best {
            return Some(Found {
                line: from,
                hits: vec![b.hit],
                approximate: true,
            });
        }
        self.forward(tag, from, 8)
    }
}

/// Sorted distinct pages of some hits.
pub fn pages_of(hits: &[Hit]) -> Vec<u32> {
    let mut p: Vec<u32> = hits.iter().map(|h| h.page).collect();
    p.sort_unstable();
    p.dedup();
    p
}

/// Parses "Xtag,line[,col]:x,y[:w,h,d]" into [tag, line, x, y, w, h, d], dropping the
/// optional column. None when malformed.
fn fields(ln: &str) -> Option<Vec<f64>> {
    let mut out = Vec::with_capacity(7);
    for (g, group) in ln[1..].split(':').enumerate() {
        for (i, tok) in group.split(',').enumerate() {
            if g == 0 && i == 2 {
                continue; // column
            }
            out.push(tok.trim().parse::<f64>().ok()?);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TINY: &str = "SyncTeX Version:1
Input:1:/work/./main.tex
Input:2:/work/sec/intro.tex
Output:pdf
Magnification:1000
Unit:1
X Offset:0
Y Offset:0
Content:
!100
{1
[1,40:4736286,6000000:30000000,40000000,0
(1,12:4736286,8000000:30000000,500000,100000
g1,12:5000000,8000000
k1,40:6000000,8000000:100
g1,13:7000000,8000000
)
(2,3:4736286,9000000:30000000,500000,100000
g2,3:5000000,9000000
)
h1,30:4736286,20000000:10000000,5000000,0
]
}1
{2
[1,40:4736286,6000000:30000000,40000000,0
(1,14:4736286,8000000:30000000,500000,100000
g1,14:5000000,8000000
)
]
}2
Postamble:
Count:10
";

    #[test]
    fn paths_and_tags() {
        let ix = Index::parse(TINY);
        assert_eq!(ix.tag("main.tex"), Some(1));
        assert_eq!(ix.tag("sec/intro.tex"), Some(2));
        assert_eq!(ix.tag("intro.tex"), Some(2));
        assert_eq!(ix.tag("nope.tex"), None);
        assert_eq!(ix.pages, 2);
    }

    #[test]
    fn glue_lines_and_fallbacks() {
        let ix = Index::parse(TINY);
        let f = ix.forward(1, 12, 8).unwrap();
        assert_eq!(
            (f.line, f.approximate, pages_of(&f.hits)),
            (12, false, vec![1])
        );
        assert_eq!(pages_of(&ix.forward(1, 14, 8).unwrap().hits), vec![2]);
        assert_eq!(pages_of(&ix.forward(2, 3, 8).unwrap().hits), vec![1]);
        // line 40 only has kerns and page boxes: a line without words looks nearby
        let near = ix.forward(1, 11, 8).unwrap();
        assert!(near.approximate);
        assert_eq!(near.line, 12);
        // a void box stamped with line 30 (an image)
        let img = ix.forward(1, 30, 0).unwrap();
        assert!(img.approximate);
        assert_eq!(pages_of(&img.hits), vec![1]);
        let r = ix.range(1, 12, 14).unwrap();
        assert_eq!(pages_of(&r.hits), vec![1, 2]);
        // y in points from the top: baseline 8000000 sp, height 500000 sp
        let h = ix.exact(1, 12)[0];
        assert!((h.top - (8000000.0 - 500000.0) / SP_PER_BP).abs() < 1e-6);
    }

    #[test]
    fn lab08_pages() {
        // Lenny's Lab 08 report (LuaLaTeX, lennylab class): each line's true page from a
        // unique four-word match in the PDF (see the editor's synctex study).
        let gz = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/lab08/lab08.synctex.gz"
        ))
        .unwrap();
        let mut text = String::new();
        std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&gz[..]), &mut text)
            .unwrap();
        let ix = Index::parse(&text);
        let tag = ix.tag("lab08.tex").unwrap();
        let truth = include_str!("../../tests/fixtures/lab08/line-pages.txt");
        let (mut ok, mut n) = (0, 0);
        for l in truth.lines() {
            let (line, page) = l.split_once(' ').unwrap();
            let (line, page): (u32, u32) = (line.parse().unwrap(), page.parse().unwrap());
            n += 1;
            if let Some(f) = ix.forward(tag, line, 8) {
                if pages_of(&f.hits).contains(&page) {
                    ok += 1;
                } else {
                    eprintln!(
                        "line {line}: page {page}, got {:?} via {} {}",
                        pages_of(&f.hits),
                        f.line,
                        f.approximate
                    );
                }
            }
        }
        // Misses: line 265 is a section title also printed in the contents (page 2), and
        // line 293's last words run onto page 10 inside a box SyncTeX tags with no glue.
        assert!(n > 50);
        assert!(ok * 100 >= n * 95, "{ok} of {n} (line, page) pairs found");
    }
}
