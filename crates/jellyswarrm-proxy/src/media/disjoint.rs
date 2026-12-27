//! Union-find over item positions; the earliest position represents its set.

pub(crate) struct DisjointSets(Vec<usize>);

impl DisjointSets {
    pub(crate) fn new(len: usize) -> Self {
        Self((0..len).collect())
    }

    pub(crate) fn find(&mut self, index: usize) -> usize {
        if self.0[index] != index {
            self.0[index] = self.find(self.0[index]);
        }
        self.0[index]
    }

    pub(crate) fn union(&mut self, left: usize, right: usize) {
        let (left, right) = (self.find(left), self.find(right));
        self.0[left.max(right)] = left.min(right);
    }
}
