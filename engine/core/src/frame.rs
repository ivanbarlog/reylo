//! Window frames: whether a frame always holds the row it is computed for, which every database's
//! engine asks of a window call before it lets an aggregate or `first_value` follow its argument.
//! Each database reads its own frame clause into a [`Frame`], and judges each offset bound itself
//! ([`Reach`]): the bounds' kinds are the same in every dialect, but what an offset can do to a
//! bound is the dialect's arithmetic.

/// One end of a window frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    UnboundedPreceding,
    /// `n PRECEDING`.
    Preceding(Reach),
    CurrentRow,
    /// `n FOLLOWING`.
    Following(Reach),
    UnboundedFollowing,
}

/// Whether an offset bound is known to stay on the far side of the current row: a start `n
/// PRECEDING` at or before it, an end `n FOLLOWING` at or after it. A ROWS or GROUPS offset is a
/// count, which every dialect refuses negative, so it always does; a RANGE offset is a distance
/// the dialect adds to the current row's value, which only the dialect can judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Always,
    /// The offset can carry the bound past the current row, or nothing says it cannot.
    Unknown,
}

/// What a frame leaves out of itself (`EXCLUDE …`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exclude {
    NoOthers,
    Ties,
    CurrentRow,
    Group,
}

/// A window frame, as its clause spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    pub start: Bound,
    pub end: Bound,
    pub exclude: Exclude,
}

impl Frame {
    /// The frame a window with no frame clause has, `RANGE BETWEEN UNBOUNDED PRECEDING AND
    /// CURRENT ROW`: every row through the current row's last peer, and the whole partition
    /// without `ORDER BY`.
    pub const DEFAULT: Frame = Frame { start: Bound::UnboundedPreceding, end: Bound::CurrentRow, exclude: Exclude::NoOthers };

    /// Whether the frame holds the current row of every row it is computed for. A start before or
    /// at the current row and an end at or after it hold it; a start `n FOLLOWING` or an end `n
    /// PRECEDING` can leave it out, and so can an offset that may not reach it, and `EXCLUDE
    /// CURRENT ROW` and `EXCLUDE GROUP` do (`EXCLUDE TIES` keeps it). A start `UNBOUNDED
    /// FOLLOWING` and an end `UNBOUNDED PRECEDING`, which every parser refuses, hold nothing.
    pub fn holds_current_row(&self) -> bool {
        let start = match self.start {
            Bound::UnboundedPreceding | Bound::CurrentRow | Bound::Preceding(Reach::Always) => true,
            Bound::Preceding(Reach::Unknown) | Bound::Following(_) | Bound::UnboundedFollowing => false,
        };
        let end = match self.end {
            Bound::UnboundedFollowing | Bound::CurrentRow | Bound::Following(Reach::Always) => true,
            Bound::Following(Reach::Unknown) | Bound::Preceding(_) | Bound::UnboundedPreceding => false,
        };
        let exclude = match self.exclude {
            Exclude::NoOthers | Exclude::Ties => true,
            Exclude::CurrentRow | Exclude::Group => false,
        };
        start && end && exclude
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_current_row() {
        use Bound::*;
        let frame = |start, end, exclude| Frame { start, end, exclude }.holds_current_row();
        let starts = [(UnboundedPreceding, true), (Preceding(Reach::Always), true), (Preceding(Reach::Unknown), false), (CurrentRow, true), (Following(Reach::Always), false), (UnboundedFollowing, false)];
        let ends = [(UnboundedPreceding, false), (Preceding(Reach::Always), false), (CurrentRow, true), (Following(Reach::Always), true), (Following(Reach::Unknown), false), (UnboundedFollowing, true)];
        for (start, holds_start) in starts {
            for (end, holds_end) in ends {
                assert_eq!(frame(start, end, Exclude::NoOthers), holds_start && holds_end, "{start:?} to {end:?}");
                assert_eq!(frame(start, end, Exclude::Ties), holds_start && holds_end, "{start:?} to {end:?} excluding ties");
                assert!(!frame(start, end, Exclude::CurrentRow) && !frame(start, end, Exclude::Group), "{start:?} to {end:?} excluding the row");
            }
        }
        assert!(Frame::DEFAULT.holds_current_row());
    }
}
