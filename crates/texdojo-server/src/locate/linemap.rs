//! Line numbers across two versions of a file: an agent asks about a line of its working
//! copy, but the PDF was built from an earlier commit.

/// One hunk of a zero-context diff. A side with no lines has `start` = the line before
/// the change, as git writes it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Hunk {
    old_start: u32,
    old_lines: u32,
    new_start: u32,
    new_lines: u32,
}

#[derive(Debug, Clone, Default)]
pub struct LineMap {
    hunks: Vec<Hunk>,
}

impl LineMap {
    pub fn new(old: &str, new: &str) -> LineMap {
        if old == new {
            return LineMap::default();
        }
        let mut opts = git2::DiffOptions::new();
        opts.context_lines(0);
        let mut hunks = Vec::new();
        if let Ok(p) =
            git2::Patch::from_buffers(old.as_bytes(), None, new.as_bytes(), None, Some(&mut opts))
        {
            for i in 0..p.num_hunks() {
                if let Ok((h, _)) = p.hunk(i) {
                    hunks.push(Hunk {
                        old_start: h.old_start(),
                        old_lines: h.old_lines(),
                        new_start: h.new_start(),
                        new_lines: h.new_lines(),
                    });
                }
            }
        }
        LineMap { hunks }
    }

    /// A line of the new version in the old one. `Err(nearest)` when the line is new or
    /// changed: `nearest` is the old line just above the change (0 at the top).
    pub fn to_old(&self, n: u32) -> Result<u32, u32> {
        map(&self.hunks, n, |h| {
            (h.new_start, h.new_lines, h.old_start, h.old_lines)
        })
    }

    /// A line of the old version in the new one; `Err` as for `to_old`.
    pub fn to_new(&self, o: u32) -> Result<u32, u32> {
        map(&self.hunks, o, |h| {
            (h.old_start, h.old_lines, h.new_start, h.new_lines)
        })
    }

    /// The new version's changed lines, as inclusive ranges. A deletion counts as the
    /// line above it (or line 1).
    pub fn changed(&self) -> Vec<(u32, u32)> {
        self.hunks
            .iter()
            .map(|h| {
                if h.new_lines == 0 {
                    let l = h.new_start.max(1);
                    (l, l)
                } else {
                    (h.new_start, h.new_start + h.new_lines - 1)
                }
            })
            .collect()
    }
}

fn map(hunks: &[Hunk], n: u32, sides: impl Fn(&Hunk) -> (u32, u32, u32, u32)) -> Result<u32, u32> {
    let mut out = n;
    for h in hunks {
        let (fs, fl, ts, tl) = sides(h);
        let first = if fl == 0 { fs + 1 } else { fs };
        if n < first {
            break;
        }
        if fl > 0 && n < fs + fl {
            // inside the changed lines
            return Err(if tl == 0 { ts } else { ts.saturating_sub(1) });
        }
        let from_end = if fl == 0 { fs + 1 } else { fs + fl };
        let to_end = if tl == 0 { ts + 1 } else { ts + tl };
        out = n - from_end + to_end;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[&str]) -> String {
        lines.iter().map(|l| format!("{l}\n")).collect()
    }

    #[test]
    fn insert_delete_change() {
        let old = text(&["a", "b", "c", "d", "e", "f", "g"]);
        // insert two after b, delete e, change g
        let new = text(&["a", "b", "x", "y", "c", "d", "f", "G"]);
        let m = LineMap::new(&old, &new);
        assert_eq!(m.to_old(1), Ok(1));
        assert_eq!(m.to_old(2), Ok(2));
        assert_eq!(m.to_old(3), Err(2));
        assert_eq!(m.to_old(4), Err(2));
        assert_eq!(m.to_old(5), Ok(3));
        assert_eq!(m.to_old(6), Ok(4));
        assert_eq!(m.to_old(7), Ok(6));
        assert_eq!(m.to_old(8), Err(6));
        assert_eq!(m.to_new(5), Err(6));
        assert_eq!(m.to_new(6), Ok(7));
        assert_eq!(m.to_new(3), Ok(5));
        assert_eq!(m.changed(), vec![(3, 4), (6, 6), (8, 8)]);
    }

    #[test]
    fn same_text() {
        let t = text(&["a", "b"]);
        let m = LineMap::new(&t, &t);
        assert!(m.hunks.is_empty());
        assert_eq!(m.to_old(2), Ok(2));
    }
}
