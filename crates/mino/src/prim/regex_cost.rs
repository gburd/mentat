//! What a pattern can cost, read off its syntax tree before it is compiled.
//!
//! The `regex` crate runs a pattern in one pass over the text if it can: then
//! the pattern is _plain_. `fancy-regex` runs the others by backtracking, and
//! hands their plain pieces to the `regex` crate. Nothing can stop a pass in the
//! middle, or backtracking while it doesn't look at the text. So the numbers
//! here are for the worst text, not for a usual one. The factors were measured
//! on a server from 2023.

use fancy_regex::{Assertion, Expr, LookAround};
use std::ops::Range;

/// The states that the `regex` crate needs for a class such as `\w`, which has
/// 700 ranges.
const LARGE_CLASS: u64 = 350;

/// How many times `fancy-regex` compiles a group inside itself, if the group calls
/// itself.
const INSIDE_ITSELF: usize = 19;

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
    /// The pieces that `fancy-regex` hands to the `regex` crate.
    pub parts: u64,
    whole: Piece,
}

impl Cost {
    pub fn new(source: &str, expr: &Expr) -> Cost {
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
        if groups.recurs {
            whole.looped = whole.looped.max(groups.looped());
            if whole.recursion == Recursion::Together && whole.looped > 0 {
                let saves = groups.known.iter().flatten().map(|piece| piece.saves);
                let once = saves.fold(whole.saves, u64::saturating_add);
                whole.looped = once.saturating_mul(INSIDE_ITSELF as u64);
            }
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
            memory,
            optimize: source.len() <= 4096 && !expr.has_descendant_or_self(not_for),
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
        far.max(near)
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
    /// position saved since the branch before, each position once. Between two bytes of
    /// the text it goes through the pattern once, and each node saves two positions or
    /// more for a branch.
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
    /// once, with each repeat written out that can take no text.
    saves: u64,
    /// The most of these on one way through it, without those in a loop that leaves a
    /// branch to go back to each time around; and the most in one time around a loop.
    path: u64,
    looped: u64,
    recursion: Recursion,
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

/// Whether a group is called from inside itself, and whether each level of that leaves a
/// branch to go back to.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Recursion {
    None,
    /// Each does, as the call is in a loop.
    Branches,
    /// That isn't known yet.
    Open,
    /// The positions of all levels can belong to one branch.
    Together,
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
    path: 0,
    looped: 0,
    recursion: Recursion::None,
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
                any_case |= *casei;
            }
        }
        // The other case of a character can take more bytes.
        let states = text.len() as u64 * if any_case { 4 } else { 1 };
        // All places in it that a pass is at have the same byte before them, in any
        // case, apart from the first.
        let mut bytes = text.to_uppercase().to_lowercase().into_bytes();
        bytes.sort_unstable();
        let most = bytes.chunk_by(|a, b| a == b).map(<[u8]>::len).max();
        let positions = text.len().min(1 + most.unwrap_or(0));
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
                let literal = |expr: &Expr| matches!(expr, Expr::Literal { .. });
                let pieces =
                    exprs
                        .chunk_by(|a, b| literal(a) && literal(b))
                        .map(|exprs| match exprs {
                            [Expr::Literal { .. }, ..] => Piece::literal(exprs),
                            _ => Piece::of(&exprs[0], groups),
                        });
                Piece::all(pieces, true)
            }
            Expr::Alt(alternatives) => {
                let (mut looks, mut empty, mut path) = (true, false, 0);
                let pieces = pieces.inspect(|piece| {
                    looks &= piece.looks;
                    empty |= piece.empty;
                    path = path.max(piece.path);
                });
                let mut all = Piece::all(pieces, true);
                (all.looks, all.empty, all.path) = (looks, empty, path);
                all.between = all.between.saturating_add(alternatives.len() as u64);
                all.parts += alternatives.iter().filter(|expr| !is_native(expr)).count() as u64;
                all.node(2)
            }
            Expr::Group(_) => {
                let mut all = Piece::all(pieces, true).node(3);
                all.groups += 1;
                all.between = all.between.saturating_add(2);
                all
            }
            Expr::Repeat { lo, hi, greedy, .. } => {
                Piece::all(pieces, true).repeated(*lo, *hi, *greedy)
            }
            Expr::AtomicGroup(_) => Piece::all(pieces, false).node(4).cut(),
            Expr::LookAround(_, LookAround::LookAhead) => Piece {
                empty: true,
                ..Piece::all(pieces, false).node(4).cut()
            },
            Expr::LookAround(_, LookAround::LookAheadNeg) => {
                let all = Piece::all(pieces, false).node(4).cut();
                Piece {
                    empty: true,
                    fails_unseen: all.fails_unseen || !all.looks,
                    ..all
                }
            }
            Expr::SubroutineCall(group) => groups.call(*group),
            // `fancy-regex` compiles nothing for it, and can take what is around it for a
            // plain pattern. What it defines counts where it is called.
            Expr::DefineGroup { .. } => EMPTY,
            // A group that hasn't matched, or the wrong place, makes these fail
            // at once. Comparing in another case takes as long as a few positions.
            Expr::Backref { .. }
            | Expr::BackrefWithRelativeRecursionLevel { .. }
            | Expr::KeepOut
            | Expr::ContinueFromPreviousMatchEnd
            | Expr::BackrefExistsCondition { .. }
            | Expr::BacktrackingControlVerb(_) => Piece {
                far: 260,
                fails_unseen: true,
                ..ANY_LENGTH
            },
            // Every kind is listed, since one that isn't plain for `fancy-regex` must not
            // be plain here, and the other way round. An `AstNode` doesn't compile.
            Expr::Assertion(_)
            | Expr::GeneralNewline { .. }
            | Expr::LiteralBytes { .. }
            | Expr::LookAround(_, LookAround::LookBehind | LookAround::LookBehindNeg)
            | Expr::Conditional { .. }
            | Expr::Absent(_)
            | Expr::AstNode(..) => {
                let all = Piece::all(pieces, false).node(4).cut();
                Piece {
                    reach: usize::MAX,
                    // `(?~a)` is a loop.
                    looped: all.looped.max(all.path),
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
                path: all.path.saturating_add(piece.path),
                recursion: all.recursion.max(piece.recursion),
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
        self.path = self.path.saturating_add(saves);
        self.steps = self.steps.saturating_add(4);
        self
    }

    /// Without the branches in it, which are dropped after a match. The positions stay,
    /// each of them once, from any way that the loops in it went.
    fn cut(mut self) -> Piece {
        self.path = self.saves;
        if self.recursion > Recursion::None {
            self.recursion = Recursion::Together;
        }
        self
    }

    fn repeated(mut self, lo: usize, hi: usize, greedy: bool) -> Piece {
        // An endless repeat is one more loop at the end.
        let times = if hi == usize::MAX { lo } else { hi }.max(1) as u64;
        self.positions = self.positions.saturating_mul(times);
        self.between = self.between.saturating_add(1).saturating_mul(times);
        self.states = self.states.saturating_mul(times);
        self.reach = match hi {
            usize::MAX => usize::MAX,
            hi => self.reach.saturating_mul(hi),
        };
        if !greedy || lo > 1 {
            // Several times around can have one branch between them.
            self.path = self.saves;
        }
        if hi > 1 {
            self.looped = self.looped.max(self.path.saturating_add(2));
            if greedy && lo == 0 {
                self.path = 0;
                if self.recursion == Recursion::Open {
                    self.recursion = Recursion::Branches;
                }
            }
        }
        if self.empty {
            self.saves = self.saves.saturating_add(2).saturating_mul(times);
        }
        self.empty |= lo == 0;
        // Once is enough for the steps: it looks at the text each time around, or
        // else the positions that it saves count for more.
        self.steps = self.steps.saturating_add(2);
        self.looks &= lo > 0;
        self.node(2)
    }
}

/// Whether `fancy-regex` runs this itself, and not by the `regex` crate, when it is an
/// alternative of its own.
fn is_native(expr: &Expr) -> bool {
    match expr {
        Expr::Empty | Expr::Any { .. } | Expr::Delegate { .. } | Expr::Literal { .. } => true,
        Expr::Concat(exprs) => exprs
            .iter()
            .all(|expr| matches!(expr, Expr::Literal { .. })),
        _ => false,
    }
}

/// Whether only the backtracking engine has this assertion.
fn needs_backtracking(a: &Assertion) -> bool {
    match a {
        Assertion::EndTextIgnoreTrailingNewlines { .. }
        | Assertion::LeftWordHalfBoundary
        | Assertion::RightWordHalfBoundary
        | Assertion::StartLineOniguruma { .. } => true,
        Assertion::StartText
        | Assertion::EndText
        | Assertion::StartLine { .. }
        | Assertion::EndLine { .. }
        | Assertion::LeftWordBoundary
        | Assertion::RightWordBoundary
        | Assertion::WordBoundary
        | Assertion::NotWordBoundary => false,
    }
}

/// Make `(?(DEFINE)...)*` a single definition. It matches nothing either way, but
/// [`Expr::to_str`] would leave the `*` to what is before it.
pub fn define_once(expr: &mut Expr) {
    expr.children_iter_mut().for_each(define_once);
    if let Expr::Repeat { child, .. } = expr {
        if let Expr::DefineGroup { .. } = **child {
            *expr = std::mem::replace(child, Expr::Empty);
        }
    }
}

/// The copy of a pattern in which `fancy-regex` puts the group itself in the place
/// of each reference to it. It finds out from that where a match can start.
#[derive(Default)]
struct Copies {
    nodes: u64,
    references: usize,
    /// The groups that this is in the place of. None of them is copied into itself.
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

/// The most nodes of a pattern inside each other, where a call of a group and a
/// reference to one have the group inside them. [`Cost::new`] and `fancy-regex` go
/// through them by recursion. If there are more than `most`, this can be any number
/// above it.
pub fn levels(expr: &Expr, most: usize) -> usize {
    let mut nesting = Nesting::default();
    nesting.groups.push((0, 0..0));
    let (levels, last) = nesting.walk(expr);
    nesting.groups[0] = (last, 0..nesting.calls.len());
    levels + last + nesting.called(most).max(nesting.copied())
}

#[derive(Default)]
struct Nesting {
    /// The whole pattern, then each group: how many levels down its last call or
    /// reference is, or 0 if it has none, and which of `calls` are in it.
    groups: Vec<(usize, Range<usize>)>,
    /// The groups that are called, and that are referred to.
    calls: Vec<usize>,
    references: Vec<usize>,
}

impl Nesting {
    /// How many levels `expr` has, and how many down to its last call or reference.
    fn walk(&mut self, expr: &Expr) -> (usize, usize) {
        let (mut levels, mut last) = (0, 0);
        let (group, first) = (self.groups.len(), self.calls.len());
        match expr {
            Expr::Group(_) => self.groups.push((0, 0..0)),
            Expr::SubroutineCall(group) => {
                self.calls.push(*group);
                last = 1;
            }
            Expr::Backref { group, .. } => {
                self.references.push(*group);
                last = 1;
            }
            _ => {}
        }
        // Rewriting puts three repeats in a row two levels further down.
        let here = match expr {
            Expr::Concat(exprs) if three_repeats(exprs).next().is_some() => 3,
            _ => 1,
        };
        for child in expr.children_iter() {
            let (below, to_last) = self.walk(child);
            levels = levels.max(below);
            if to_last > 0 {
                last = last.max(to_last + here);
            }
        }
        if let Expr::Group(_) = expr {
            self.groups[group] = (last, first..self.calls.len());
        }
        (levels + here, last)
    }

    fn last(&self, group: usize) -> usize {
        self.groups.get(group).map_or(0, |(last, _)| *last)
    }

    /// The groups that `group` calls.
    fn calls(&self, group: usize) -> &[usize] {
        let calls = self.groups.get(group).map(|(_, calls)| calls.clone());
        &self.calls[calls.unwrap_or_default()]
    }

    /// The levels from one call to the next, for the longest way through calls.
    fn called(&self, most: usize) -> usize {
        let mut groups = self.calls.clone();
        groups.sort_unstable();
        groups.dedup();
        groups.retain(|group| self.last(*group) > 0);
        let once = groups.iter().map(|group| self.last(*group)).sum();
        if once > most {
            return once;
        }
        let times = |group: usize| if self.recurs(group) { INSIDE_ITSELF } else { 1 };
        let all = groups.iter().map(|group| times(*group) * self.last(*group));
        all.sum()
    }

    /// Whether a group calls itself, or one that gets back to it.
    fn recurs(&self, group: usize) -> bool {
        let mut seen = vec![false; self.groups.len()];
        let mut todo = vec![group];
        while let Some(next) = todo.pop() {
            for called in self.calls(next) {
                if *called == group {
                    return true;
                }
                if seen.get(*called) == Some(&false) {
                    seen[*called] = true;
                    todo.push(*called);
                }
            }
        }
        false
    }

    /// The same for the groups that [`Copies`] puts inside each other.
    fn copied(&self) -> usize {
        let mut groups = [&self.calls[..], &self.references].concat();
        groups.sort_unstable();
        groups.dedup();
        let mut lasts: Vec<usize> = groups.iter().map(|group| self.last(*group)).collect();
        lasts.sort_unstable();
        lasts.iter().rev().take(MAX_COPIES.0).sum()
    }
}

/// Whether a group can call itself before it has taken any text, as in `((\g<1>?)a)`.
/// `fancy-regex` refuses `(\g<1>?a)`, but not a call that is in another group. All levels
/// of such a recursion are at one place of the text, where nothing bounds what they keep.
pub fn recurs_in_place(expr: &Expr) -> bool {
    let groups = Groups::new(expr).called;
    let mut starts = Starts {
        takes_text: vec![None; groups.len()],
        groups,
    };
    let (mut calling, mut left) = (vec![], vec![]);
    for (group, body) in starts.groups.clone().into_iter().enumerate() {
        let mut calls = vec![];
        starts.walk(body, &mut calls);
        left.push(!calls.is_empty());
        if !calls.is_empty() {
            calling.push((group, calls));
        }
    }
    // Take out the groups that call none of those left. What stays gets back to itself.
    // This goes round once for each call inside another, which `levels` bounds.
    loop {
        let before = calling.len();
        calling.retain(|(group, calls)| {
            left[*group] = calls.iter().any(|called| left[*called]);
            left[*group]
        });
        if calling.len() == before {
            return before > 0;
        }
    }
}

/// See [`recurs_in_place`].
struct Starts<'a> {
    groups: Vec<&'a Expr>,
    /// Whether each group always takes text, if that is known.
    takes_text: Vec<Option<bool>>,
}

impl<'a> Starts<'a> {
    /// Whether `expr` can't match without taking text, or false if that isn't certain.
    /// Adds the groups that it can call before it has taken any to `calls`.
    fn walk(&mut self, expr: &'a Expr, calls: &mut Vec<usize>) -> bool {
        match expr {
            Expr::Any { .. }
            | Expr::Literal { .. }
            | Expr::LiteralBytes { .. }
            | Expr::GeneralNewline { .. }
            | Expr::Delegate { .. } => true,
            // What these contain doesn't run.
            Expr::DefineGroup { .. } | Expr::Repeat { hi: 0, .. } => false,
            // It stops at the first that takes text.
            Expr::Concat(exprs) => exprs.iter().any(|expr| self.walk(expr, calls)),
            Expr::Alt(exprs) => {
                let mut all = true;
                for expr in exprs {
                    all &= self.walk(expr, calls);
                }
                all
            }
            Expr::Group(expr) => self.walk(expr, calls),
            Expr::AtomicGroup(expr) => self.walk(expr, calls),
            Expr::Repeat { child, lo, .. } => self.walk(child, calls) && *lo > 0,
            Expr::Conditional {
                condition,
                true_branch,
                false_branch,
            } => {
                let holds = self.walk(condition, calls) || self.walk(true_branch, calls);
                self.walk(false_branch, calls) && holds
            }
            Expr::SubroutineCall(group) if *group < self.groups.len() => {
                calls.push(*group);
                self.group_takes_text(*group)
            }
            Expr::Backref { group, .. } if *group < self.groups.len() => {
                self.group_takes_text(*group)
            }
            _ => {
                for child in expr.children_iter() {
                    self.walk(child, calls);
                }
                false
            }
        }
    }

    fn group_takes_text(&mut self, group: usize) -> bool {
        if let Some(known) = self.takes_text[group] {
            return known;
        }
        self.takes_text[group] = Some(false);
        let takes = self.walk(self.groups[group], &mut vec![]);
        self.takes_text[group] = Some(takes);
        takes
    }
}

/// The groups of a pattern.
struct Groups<'a> {
    /// The whole pattern, then what is in each group.
    called: Vec<&'a Expr>,
    known: Vec<Option<Piece>>,
    /// The groups that this is in a call of, and whether any is called from inside itself.
    inside: Vec<usize>,
    recurs: bool,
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
            inside: vec![],
            recurs: false,
        }
    }

    /// The most positions in one time around a loop of a called group, now that all of
    /// these are known. While they weren't, a call back counted as nothing.
    fn looped(&mut self) -> u64 {
        let called = (0..self.called.len()).filter(|group| self.known[*group].is_some());
        let called: Vec<&Expr> = called.map(|group| self.called[group]).collect();
        let looped = called.iter().map(|body| Piece::of(body, self).looped);
        looped.max().unwrap_or(0)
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
        if self.inside.contains(&group) {
            self.recurs = true;
            return Piece {
                recursion: Recursion::Open,
                ..again
            };
        }
        self.inside.push(group);
        let mut piece = Piece::of(self.called[group], self).node(4);
        self.inside.pop();
        piece.plain = false;
        piece.groups = 0;
        // Each call has its own copy of what the `regex` crate runs.
        piece.parts = piece.parts.max(1);
        if piece.recursion > Recursion::None {
            piece.parts = piece.parts.saturating_mul(INSIDE_ITSELF as u64);
        }
        if piece.recursion == Recursion::Open {
            piece.recursion = Recursion::Together;
        }
        self.known[group] = Some(piece);
        piece
    }
}

#[cfg(test)]
mod tests {
    use super::Cost;
    use fancy_regex::Expr;

    /// The estimate for a pass isn't below what the slowest engine of the `regex`
    /// crate was measured to take for each byte of the worst text.
    #[test]
    fn a_pass_is_not_underestimated() {
        let many = |piece: &str, n| format!("(?:{}.)*b", piece.repeat(n));
        let deep = |n| format!("{}a{}b", "(?:".repeat(n), ")*".repeat(n));
        for (pattern, nanoseconds) in [
            (many("(?:|)", 200), 1173),
            (many("()", 200), 2269),
            (many("(|)", 200), 3559),
            (many(r"(?:\b|\B)", 200), 7473),
            (deep(20), 236),
            (format!(".*{}b", "ab".repeat(200)), 1459),
            (format!("(?i).*{}b", "kK\u{212a}".repeat(200)), 4282),
            (many("(a)?", 200), 18_106),
            ("(?:a{1,50}){1,60}b".into(), 32_224),
        ] {
            let tree = Expr::parse_tree(&pattern).unwrap();
            let pass = Cost::new(&pattern, &tree.expr).pass(1);
            assert!(pass >= nanoseconds, "{pattern}: {pass}");
        }
    }
}
