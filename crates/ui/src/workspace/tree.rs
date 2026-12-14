//! How panes divide the window: a tree whose branches are rows or columns. It knows nothing
//! about what the leaves are, which keeps the awkward part easy to test.

use gpui::Axis;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Up,
    Down,
}

impl Side {
    pub fn axis(self) -> Axis {
        match self {
            Self::Left | Self::Right => Axis::Horizontal,
            Self::Up | Self::Down => Axis::Vertical,
        }
    }

    fn before(self) -> bool {
        matches!(self, Self::Left | Self::Up)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Tree<T> {
    Leaf(T),
    Split {
        axis: Axis,
        children: Vec<Tree<T>>,
        /// The share of the space each child gets. They add up to one.
        shares: Vec<f32>,
    },
}

/// No child can be made smaller than this.
const MIN_SHARE: f32 = 0.1;

impl<T: Clone + PartialEq> Tree<T> {
    pub fn leaves(&self) -> Vec<T> {
        match self {
            Self::Leaf(leaf) => vec![leaf.clone()],
            Self::Split { children, .. } => children.iter().flat_map(Self::leaves).collect(),
        }
    }

    /// Puts `new` beside `target`. Splitting along an existing row or column joins it, so three
    /// panes in a row are siblings rather than nested pairs.
    pub fn split(&mut self, target: &T, new: T, side: Side) -> bool {
        match self {
            Self::Leaf(leaf) if leaf == target => {
                let old = Self::Leaf(leaf.clone());
                let new = Self::Leaf(new);
                *self = Self::Split {
                    axis: side.axis(),
                    children: if side.before() {
                        vec![new, old]
                    } else {
                        vec![old, new]
                    },
                    shares: vec![0.5, 0.5],
                };
                true
            }
            Self::Leaf(_) => false,
            Self::Split {
                axis,
                children,
                shares,
            } => {
                let position = children
                    .iter()
                    .position(|child| matches!(child, Self::Leaf(leaf) if leaf == target));
                if let Some(index) = position.filter(|_| *axis == side.axis()) {
                    let half = shares[index] / 2.;
                    shares[index] = half;
                    shares.insert(index, half);
                    let at = if side.before() { index } else { index + 1 };
                    children.insert(at, Self::Leaf(new));
                    return true;
                }
                children
                    .iter_mut()
                    .any(|child| child.split(target, new.clone(), side))
            }
        }
    }

    /// Removes a leaf and gives its space to its siblings. The last leaf can't be removed.
    pub fn remove(&mut self, target: &T) -> bool {
        let Self::Split {
            children, shares, ..
        } = self
        else {
            return false;
        };
        let position = children
            .iter()
            .position(|child| matches!(child, Self::Leaf(leaf) if leaf == target));
        let removed = if let Some(index) = position {
            children.remove(index);
            let freed = shares.remove(index);
            let rest = 1. - freed;
            for share in shares.iter_mut() {
                *share /= rest;
            }
            true
        } else {
            children.iter_mut().any(|child| child.remove(target))
        };
        if removed {
            self.flatten();
        }
        removed
    }

    /// Collapses a split of one, and merges a row directly inside a row.
    fn flatten(&mut self) {
        let Self::Split {
            axis,
            children,
            shares,
        } = self
        else {
            return;
        };
        if children.len() == 1 {
            *self = children.remove(0);
            return;
        }
        let mut index = 0;
        while index < children.len() {
            let nested =
                matches!(&children[index], Self::Split { axis: inner, .. } if inner == axis);
            if nested
                && let Self::Split {
                    children: inner,
                    shares: inner_shares,
                    ..
                } = children.remove(index)
            {
                let share = shares.remove(index);
                let count = inner.len();
                children.splice(index..index, inner);
                shares.splice(index..index, inner_shares.iter().map(|inner| inner * share));
                index += count;
            } else {
                index += 1;
            }
        }
    }

    fn at(&mut self, path: &[usize]) -> Option<&mut Self> {
        match (path, self) {
            ([], tree) => Some(tree),
            ([first, rest @ ..], Self::Split { children, .. }) => {
                children.get_mut(*first)?.at(rest)
            }
            _ => None,
        }
    }

    /// Moves the divider after child `index` to `position`, a fraction of the whole split.
    pub fn move_divider(&mut self, path: &[usize], index: usize, position: f32) {
        if let Some(Self::Split { shares, .. }) = self.at(path)
            && index + 1 < shares.len()
        {
            let before: f32 = shares[..index].iter().sum();
            let pair = shares[index] + shares[index + 1];
            let smallest = MIN_SHARE.min(pair / 2.);
            let first = (position - before).clamp(smallest, pair - smallest);
            shares[index] = first;
            shares[index + 1] = pair - first;
        }
    }

    pub fn even_out(&mut self, path: &[usize]) {
        if let Some(Self::Split { shares, .. }) = self.at(path) {
            let share = 1. / shares.len() as f32;
            shares.fill(share);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shares(tree: &Tree<u32>) -> &[f32] {
        match tree {
            Tree::Split { shares, .. } => shares,
            Tree::Leaf(_) => &[],
        }
    }

    #[test]
    fn splitting_along_the_same_axis_makes_siblings() {
        let mut tree = Tree::Leaf(1);
        assert!(tree.split(&1, 2, Side::Right));
        assert!(tree.split(&2, 3, Side::Left));
        assert_eq!(tree.leaves(), [1, 3, 2]);
        assert_eq!(shares(&tree), [0.5, 0.25, 0.25]);
        assert!(!tree.split(&9, 4, Side::Up));
    }

    #[test]
    fn removing_collapses_and_merges() {
        let mut tree = Tree::Leaf(1);
        tree.split(&1, 2, Side::Right);
        tree.split(&2, 3, Side::Down);
        tree.split(&3, 4, Side::Right);
        assert_eq!(tree.leaves(), [1, 2, 3, 4]);
        // Without 2, the row of 3 and 4 sits directly in the outer row.
        assert!(tree.remove(&2));
        assert_eq!(tree.leaves(), [1, 3, 4]);
        assert_eq!(shares(&tree), [0.5, 0.25, 0.25]);
        assert!(tree.remove(&1));
        assert_eq!(shares(&tree), [0.5, 0.5]);
        assert!(tree.remove(&3));
        assert_eq!(tree, Tree::Leaf(4));
        assert!(!tree.remove(&4));
    }

    #[test]
    fn dividers_stop_before_a_pane_disappears() {
        let mut tree = Tree::Leaf(1);
        tree.split(&1, 2, Side::Right);
        tree.move_divider(&[], 0, 0.7);
        assert!((shares(&tree)[0] - 0.7).abs() < 1e-6);
        tree.move_divider(&[], 0, 1.5);
        assert!((shares(&tree)[0] - 0.9).abs() < 1e-6);
        tree.even_out(&[]);
        assert_eq!(shares(&tree), [0.5, 0.5]);
    }
}
