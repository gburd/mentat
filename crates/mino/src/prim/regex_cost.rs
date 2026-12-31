//! What a pattern can cost, read off its syntax tree before it is compiled.
//!
//! The `regex` crate runs a pattern in one pass over the text if it can: then
//! the pattern is _plain_. `fancy-regex` runs the others by backtracking, and
//! hands their plain pieces to the `regex` crate. Nothing can stop a pass in the
//! middle, or backtracking while it doesn't look at the text. So the numbers
//! here are for the worst text, not for a usual one. The factors were measured
//! on a server from 2023.

use fancy_regex::{Assertion, Expr, LookAround};

/// The states that the `regex` crate needs for a class such as `\w`, which has
/// 700 ranges.
const LARGE_CLASS: u64 = 350;

/// The most calls of groups inside each other. `fancy-regex` compiles a call in
/// place and by recursion.
const MAX_CALLS: usize = 50;

/// The most groups inside each other, and in all, that `fancy-regex` copies for
/// references to them. See [`Copies`].
const MAX_COPIES: (usize, usize) = (19, 1024);

pub struct Cost {
    /// The pattern in the syntax of the `regex` crate, if it is plain.
    pub plain: Option<String>,
    /// `plain` is `(A)B` for the pattern `A(?=B)`: its first group is the match.
    pub hoisted: bool,
    /// The bytes that compiling it takes.
    pub memory: u64,
    /// Whether `fancy-regex` may rewrite it first.
    pub optimize: bool,
    /// The most instructions that it may have for `fancy-regex`.
    pub instructions: usize,
    /// The pieces that `fancy-regex` hands to the `regex` crate.
    pub parts: u64,
    whole: Piece,
}

impl Cost {
    /// `calls` is whether the pattern calls some of its groups.
    pub fn new(source: &str, expr: &Expr, calls: bool) -> Cost {
        let mut groups = Groups::new(expr);
        let mut plain = String::new();
        let mut whole = Piece::of(expr, &mut groups);
        let hoisted = hoist(expr, &mut groups);
        if let Some((matched, ahead)) = hoisted {
            let pieces = matched.iter().chain([ahead]);
            whole = Piece::all(pieces.map(|expr| Piece::of(expr, &mut groups)), true);
            whole.groups += 1;
            plain.push('(');
            matched.iter().for_each(|expr| expr.to_str(&mut plain, 2));
            plain.push(')');
            ahead.to_str(&mut plain, 2);
        } else if whole.plain {
            expr.to_str(&mut plain, 0);
        }
        // The slowest engine keeps the groups for each state.
        let mut memory = whole.states.saturating_mul(500 + 32 * whole.groups);
        if !whole.plain {
            let mut copies = Copies::default();
            copies.count(expr, &groups.called);
            memory = memory.saturating_add(300 * copies.nodes);
            // They take up to five times as much while they run.
            memory = memory.saturating_add(whole.parts.saturating_mul(1 << 16));
        }
        // Rewriting takes time in proportion to the square of the repeats, makes
        // `A\KB` a plain pattern, and copies the groups of `X+Y?X+`.
        let group = |expr: &Expr| matches!(expr, Expr::Group(_));
        let not_for = |expr: &Expr| match expr {
            Expr::KeepOut => true,
            Expr::Concat(exprs) => three_repeats(exprs)
                .any(|exprs| exprs.iter().any(|expr| expr.has_descendant_or_self(group))),
            _ => false,
        };
        Cost {
            plain: whole.plain.then_some(plain),
            hoisted: hoisted.is_some(),
            memory: memory.saturating_add(200 * source.len() as u64),
            optimize: source.len() <= 4096 && !expr.has_descendant_or_self(not_for),
            instructions: if calls { 1000 } else { 10_000 },
            parts: whole.parts,
            whole,
        }
    }

    pub fn groups(&self) -> usize {
        self.whole.groups as usize
    }

    /// The nanoseconds that `fancy-regex` takes to compare the classes of
    /// neighbours, each range with each.
    pub fn comparing(&self) -> u64 {
        self.whole.compared / 2
    }

    /// The most nanoseconds for one pass of a plain pattern over `bytes` bytes.
    /// The `regex` crate has engines that are a thousand times faster than this,
    /// but falls back to one that isn't when the text defeats them.
    pub fn pass(&self, bytes: usize) -> u64 {
        self.whole.pass().saturating_mul(bytes as u64)
    }

    /// The most nanoseconds for one byte of the text if a DFA of a plain pattern
    /// has to work out a new state for it: it goes through all of them.
    pub fn new_state(&self) -> u64 {
        self.whole.states.saturating_mul(10)
    }

    /// The most nanoseconds that backtracking in a text of `bytes` bytes goes on
    /// after one look at it and before the next or the next branch.
    pub fn step(&self, bytes: usize) -> u64 {
        let far = self.whole.far.saturating_mul(bytes as u64);
        // No further than the end of a short text.
        let near = self.whole.near.min(self.pass(2 * bytes + 8));
        // The end of an atomic group looks for each position saved in it among
        // those that it has seen.
        let cut = (self.stack(bytes) / 16).saturating_mul(self.whole.looped / 2);
        far.max(near).max(cut).saturating_add(self.unseen())
    }

    /// The nanoseconds for all steps that don't look at the text. To save a
    /// position, one goes through those saved since the last branch.
    fn unseen(&self) -> u64 {
        self.whole.steps.saturating_mul(20 + self.whole.saves)
    }

    /// The most branches that backtracking may go back to for all of it to end
    /// within `nanoseconds` without a look at the text.
    pub fn branches(&self, nanoseconds: u64) -> usize {
        match self.whole.fails_unseen {
            true => (nanoseconds / self.unseen().max(1)) as usize,
            false => usize::MAX,
        }
    }

    /// The most bytes that backtracking in a text of `bytes` bytes keeps: 24 for a
    /// branch to go back to, of which there are a million at most, and 16 for a
    /// position saved since the branch before. Between two bytes of the text it
    /// goes through the pattern once, and each node saves two positions or more
    /// for a branch.
    pub fn stack(&self, bytes: usize) -> u64 {
        let once = 24 + 28 * self.whole.saves;
        let most = 1_000_000 * (24 + 16 * self.whole.looped);
        once.saturating_mul(bytes as u64 + 1).min(most)
    }
}

/// Three repeats in a row, which `fancy-regex` may rewrite.
fn three_repeats(exprs: &[Expr]) -> impl Iterator<Item = &[Expr]> {
    let repeat = |expr: &Expr| matches!(expr, Expr::Repeat { .. });
    let all = move |exprs: &&[Expr]| exprs.iter().all(repeat);
    exprs.windows(3).filter(all)
}

/// `A` and `B`, for the pattern `A(?=B)` if both are plain. The `regex` crate has
/// no lookahead, but can run `(A)B`.
fn hoist<'a>(expr: &'a Expr, groups: &mut Groups) -> Option<(&'a [Expr], &'a Expr)> {
    let pieces = match expr {
        Expr::Concat(pieces) => pieces.as_slice(),
        _ => std::slice::from_ref(expr),
    };
    let (Expr::LookAround(ahead, LookAround::LookAhead), matched) = pieces.split_last()? else {
        return None;
    };
    let mut both = matched.iter().chain([&**ahead]);
    let plain = both.all(|expr| Piece::of(expr, groups).plain);
    plain.then_some((matched, ahead))
}

/// A piece of a pattern.
#[derive(Clone, Copy)]
struct Piece {
    plain: bool,
    /// The most characters and assertions in it that a pass can be at in one place
    /// of the text, with each repeat written out as the `regex` crate gets it: 8 for
    /// `(?:[ab][ac]{3}){2}`.
    positions: u64,
    /// The states that the `regex` crate has between the positions, for its groups,
    /// alternatives and repeats. A pass can go through all of them after each byte.
    between: u64,
    /// The most bytes from where it starts that decide its match, lookahead
    /// included. `usize::MAX` if there is no bound.
    reach: usize,
    groups: u64,
    /// See [`Cost::parts`]. Only for a piece that isn't plain.
    parts: u64,
    /// About how many states the `regex` crate has for it. Compiling takes 500
    /// bytes for each, and as much for a node of a pattern that backtracks.
    states: u64,
    /// The ranges of its classes, and how many pairs of ranges two neighbours in it
    /// have.
    ranges: u64,
    compared: u64,
    /// Whether it can match without taking text.
    empty: bool,
    /// The positions that backtracking saves in it if it goes through all of it
    /// once, with each repeat written out that can take no text; and the most in
    /// one time around a loop.
    saves: u64,
    looped: u64,
    /// The most nanoseconds that a plain piece of a pattern that backtracks takes:
    /// for each byte if the piece can go on to the end of the text, and for all of
    /// its reach if it can't.
    far: u64,
    near: u64,
    /// The most steps that backtracking takes in it without a look at the text,
    /// whether it always looks on the way through, and whether it can fail before
    /// it does.
    steps: u64,
    looks: bool,
    fails_unseen: bool,
}

/// The empty pattern.
const EMPTY: Piece = Piece {
    plain: true,
    positions: 0,
    between: 0,
    reach: 0,
    groups: 0,
    parts: 0,
    states: 1,
    ranges: 0,
    compared: 0,
    empty: true,
    saves: 0,
    looped: 0,
    far: 0,
    near: 0,
    steps: 0,
    looks: false,
    fails_unseen: false,
};

/// A piece that only backtracking has, and that can take or look back at as much
/// text as there is.
const ANY_LENGTH: Piece = Piece {
    plain: false,
    positions: 1,
    reach: usize::MAX,
    states: 10,
    far: 20,
    steps: 1,
    ..EMPTY
};

impl Piece {
    fn leaf(positions: usize, reach: usize, states: u64) -> Piece {
        Piece {
            positions: positions as u64,
            reach,
            states,
            empty: false,
            steps: 1,
            looks: true,
            ..EMPTY
        }
    }

    /// Literals that follow each other.
    fn literal(exprs: &[Expr]) -> Piece {
        let (mut text, mut any_case) = (String::new(), false);
        for expr in exprs {
            if let Expr::Literal { val, casei } = expr {
                text.push_str(val);
                any_case = *casei;
            }
        }
        // The other case of a character can take more bytes.
        let states = text.len() as u64 * if any_case { 4 } else { 1 };
        // All places in it that a pass is at have the same byte before them, apart
        // from the first.
        let positions = if any_case && !text.is_ascii() {
            text.len()
        } else {
            let mut bytes = text.to_ascii_lowercase().into_bytes();
            bytes.sort_unstable();
            let most = bytes.chunk_by(|a, b| a == b).map(<[u8]>::len).max();
            text.len().min(1 + most.unwrap_or(0))
        };
        Piece {
            steps: text.chars().count() as u64,
            ..Piece::leaf(positions, 4 * text.len(), states)
        }
    }

    /// The most nanoseconds for each byte that the `regex` crate goes over.
    fn pass(&self) -> u64 {
        self.positions
            .saturating_mul(20 + 2 * self.groups)
            .saturating_add(self.between.saturating_mul(10))
    }

    fn of(expr: &Expr, groups: &mut Groups) -> Piece {
        let children = expr.children_iter();
        let pieces = children.map(|child| Piece::of(child, groups));
        match expr {
            Expr::Empty => EMPTY,
            // It looks at one character more.
            Expr::Assertion(a) if !needs_backtracking(a) => Piece {
                empty: true,
                ..Piece::leaf(1, 4, 1)
            },
            Expr::Any { .. } => Piece::leaf(1, 4, 10),
            Expr::Delegate { inner, casei } => {
                let count = |class: &str| inner.matches(class).count() as u64;
                let large = count("\\w") + count("\\W") + count("\\p") + count("\\P");
                let digits = count("\\d") + count("\\D");
                let size = LARGE_CLASS * large + 30 * digits + inner.len() as u64;
                // A class such as `[a-z0-9-]` needs one state: each character is a byte.
                let bytes = inner.is_ascii() && !inner.contains(['^', '\\', '(']) && !casei;
                Piece {
                    ranges: 2 * size + 100 * large,
                    ..Piece::leaf(1, 4, if bytes { 2 } else { 10 + size })
                }
            }
            Expr::Literal { .. } => Piece::literal(std::slice::from_ref(expr)),
            Expr::Concat(exprs) => {
                // The parser makes a literal of each character.
                let run = |a: &Expr, b: &Expr| match (a, b) {
                    (Expr::Literal { casei: a, .. }, Expr::Literal { casei: b, .. }) => a == b,
                    _ => false,
                };
                let pieces = exprs.chunk_by(run).map(|exprs| match exprs {
                    [Expr::Literal { .. }, ..] => Piece::literal(exprs),
                    _ => Piece::of(&exprs[0], groups),
                });
                let mut all = Piece::all(pieces, true);
                // `fancy-regex` can turn `X+Y?X+` into `X+(?:YX+|X)`.
                if three_repeats(exprs).next().is_some() {
                    all.far = all.far.saturating_mul(2);
                    all.near = all.near.saturating_mul(2);
                }
                all
            }
            Expr::Alt(alternatives) => {
                let (mut looks, mut empty) = (true, false);
                let pieces = pieces.inspect(|piece| {
                    looks &= piece.looks;
                    empty |= piece.empty;
                });
                let mut all = Piece::all(pieces, true);
                (all.looks, all.empty) = (looks, empty);
                all.between = all.between.saturating_add(alternatives.len() as u64);
                all.parts += alternatives.len() as u64;
                all.node(2)
            }
            Expr::Group(_) => {
                let mut all = Piece::all(pieces, true).node(3);
                all.groups += 1;
                all.between = all.between.saturating_add(2);
                all
            }
            Expr::Repeat { lo, hi, .. } => Piece::all(pieces, true).repeated(*lo, *hi),
            Expr::AtomicGroup(_) => Piece::all(pieces, false).node(4),
            Expr::LookAround(_, LookAround::LookAhead) => Piece {
                empty: true,
                ..Piece::all(pieces, false).node(4)
            },
            Expr::LookAround(_, LookAround::LookAheadNeg) => {
                let all = Piece::all(pieces, false).node(4);
                Piece {
                    empty: true,
                    fails_unseen: all.fails_unseen || !all.looks,
                    ..all
                }
            }
            Expr::SubroutineCall(group) => groups.call(*group),
            // A group that hasn't matched, or the wrong place, makes these fail
            // at once. Comparing in another case takes as long as a few positions. A
            // group that refers to itself saves two positions more.
            Expr::Backref { .. }
            | Expr::KeepOut
            | Expr::ContinueFromPreviousMatchEnd
            | Expr::BackrefExistsCondition { .. }
            | Expr::BacktrackingControlVerb(_) => Piece {
                far: 260,
                saves: 2,
                fails_unseen: true,
                ..ANY_LENGTH
            },
            _ => {
                let all = Piece::all(pieces, false).node(4);
                Piece {
                    reach: usize::MAX,
                    far: all.far.max(all.pass()).max(20),
                    // Not every branch of a condition does.
                    looks: false,
                    empty: true,
                    ..all
                }
            }
        }
    }

    /// Pieces that follow each other. `plain` is whether the `regex` crate can
    /// run them if it can run each.
    fn all(pieces: impl Iterator<Item = Piece>, plain: bool) -> Piece {
        // The `regex` crate gets plain neighbours together.
        let mut together = EMPTY;
        let mut all = Piece { plain, ..EMPTY };
        let mut last = Piece {
            plain: false,
            ..EMPTY
        };
        for piece in pieces {
            let part = u64::from(piece.plain && !last.plain);
            let compared = last.ranges.saturating_mul(piece.ranges);
            if piece.plain {
                together.positions = together.positions.saturating_add(piece.positions);
                together.between = together.between.saturating_add(piece.between);
                together.groups += piece.groups;
                together.reach = together.reach.saturating_add(piece.reach);
            }
            all = Piece {
                plain: all.plain && piece.plain,
                positions: all.positions.saturating_add(piece.positions),
                between: all.between.saturating_add(piece.between),
                reach: all.reach.saturating_add(piece.reach),
                groups: all.groups + piece.groups,
                parts: all.parts + piece.parts + part,
                states: all.states.saturating_add(piece.states),
                ranges: all.ranges.saturating_add(piece.ranges),
                compared: (all.compared)
                    .saturating_add(piece.compared)
                    .saturating_add(compared),
                empty: all.empty && piece.empty,
                saves: all.saves.saturating_add(piece.saves),
                looped: all.looped.max(piece.looped),
                far: all.far.max(piece.far),
                near: all.near.max(piece.near),
                steps: all.steps.saturating_add(piece.steps),
                looks: all.looks || piece.looks,
                fails_unseen: all.fails_unseen || piece.fails_unseen,
            };
            last = piece;
        }
        if all.plain {
            all.parts = 0;
        }
        let pass = together.pass();
        if together.reach == usize::MAX {
            all.far = all.far.max(pass);
        } else {
            let bytes = together.reach as u64 + 4;
            all.near = all.near.max(pass.saturating_mul(bytes));
        }
        all
    }

    /// The node around it, which saves `saves` positions.
    fn node(mut self, saves: u64) -> Piece {
        self.states = self.states.saturating_add(2);
        self.saves = self.saves.saturating_add(saves);
        self.steps = self.steps.saturating_add(4);
        self
    }

    fn repeated(mut self, lo: usize, hi: usize) -> Piece {
        // An endless repeat is one more loop at the end.
        let times = if hi == usize::MAX { lo } else { hi }.max(1) as u64;
        self.positions = self.positions.saturating_mul(times);
        self.between = self.between.saturating_add(1).saturating_mul(times);
        self.states = self.states.saturating_mul(times);
        self.reach = match hi {
            usize::MAX => usize::MAX,
            hi => self.reach.saturating_mul(hi),
        };
        if hi > 1 {
            self.looped = self.saves.saturating_add(2);
        }
        if self.empty {
            self.saves = self.saves.saturating_add(2).saturating_mul(times);
        }
        self.empty |= lo == 0;
        // It looks each time around. If not, an endless one ends when a time
        // around takes no text, and that is one more than it needs.
        let unseen = if self.looks {
            2
        } else {
            times.saturating_add(1)
        };
        self.steps = self.steps.saturating_add(2).saturating_mul(unseen);
        self.looks &= lo > 0;
        self.node(2)
    }
}

/// Whether only the backtracking engine has this assertion.
fn needs_backtracking(a: &Assertion) -> bool {
    matches!(
        a,
        Assertion::EndTextIgnoreTrailingNewlines { .. }
            | Assertion::LeftWordHalfBoundary
            | Assertion::RightWordHalfBoundary
    )
}

/// The copy of a pattern in which `fancy-regex` puts the group itself in the place
/// of each reference to it. It finds out from that where a match can start.
#[derive(Default)]
struct Copies {
    nodes: u64,
    references: usize,
    /// The groups that this is in the place of.
    inside: Vec<usize>,
}

impl Copies {
    fn count(&mut self, expr: &Expr, groups: &[&Expr]) {
        // That is 5 GB: more than any limit allows.
        if self.nodes > 1 << 24 {
            return;
        }
        self.nodes += match expr {
            Expr::Delegate { inner, .. } => 1 + inner.len() as u64 / 64,
            _ => 1,
        };
        if let Expr::Backref { group, .. } | Expr::SubroutineCall(group) = expr {
            let (deepest, most) = MAX_COPIES;
            let copied = self.inside.len() < deepest && self.references < most;
            if copied && *group < groups.len() && !self.inside.contains(group) {
                self.references += 1;
                self.inside.push(*group);
                self.count(groups[*group], groups);
                self.inside.pop();
            }
        }
        expr.children_iter()
            .for_each(|child| self.count(child, groups));
    }
}

/// The groups of a pattern.
struct Groups<'a> {
    /// The whole pattern, then what is in each group.
    called: Vec<&'a Expr>,
    known: Vec<Option<Piece>>,
    /// The calls that this is in.
    depth: usize,
}

impl<'a> Groups<'a> {
    fn new(expr: &'a Expr) -> Groups<'a> {
        fn collect<'a>(expr: &'a Expr, called: &mut Vec<&'a Expr>) {
            if let Expr::Group(child) = expr {
                called.push(child);
            }
            expr.children_iter()
                .for_each(|child| collect(child, called));
        }
        let mut called = vec![expr];
        collect(expr, &mut called);
        Groups {
            known: vec![None; called.len()],
            called,
            depth: 0,
        }
    }

    /// A call of a group. It is compiled in place.
    fn call(&mut self, group: usize) -> Piece {
        // For a call inside the group itself. It has to look at the text first.
        let again = Piece {
            looks: true,
            ..ANY_LENGTH
        };
        if group >= self.called.len() {
            return again; // It won't compile.
        }
        if let Some(piece) = self.known[group] {
            return piece;
        }
        if self.depth == MAX_CALLS {
            return Piece {
                states: u64::MAX,
                ..again
            };
        }
        self.known[group] = Some(again);
        self.depth += 1;
        let mut piece = Piece::of(self.called[group], self).node(4);
        self.depth -= 1;
        piece.plain = false;
        piece.far = piece.far.max(piece.pass().saturating_mul(2));
        piece.groups = 0;
        self.known[group] = Some(piece);
        piece
    }
}
