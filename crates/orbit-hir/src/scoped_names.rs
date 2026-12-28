use crate::StrId;

/// What each name means where a front end is reading. Looking a name up takes the same time
/// however deeply scopes nest.
///
/// Entries are added as names come into scope, and the ones since a [`mark`](Self::mark) removed
/// when the scope ends, which brings back what they hid.
#[derive(Debug)]
pub struct ScopedNames<T> {
    /// Each name's innermost entry, by the name's index.
    innermost: Vec<Option<u32>>,
    entries: Vec<Entry<T>>,
}

#[derive(Debug)]
struct Entry<T> {
    name: StrId,
    value: T,
    /// The name's next entry outwards.
    outer: Option<u32>,
}

impl<T> Default for ScopedNames<T> {
    fn default() -> Self {
        ScopedNames {
            innermost: Vec::new(),
            entries: Vec::new(),
        }
    }
}

impl<T> ScopedNames<T> {
    pub fn add(&mut self, name: StrId, value: T) {
        if self.innermost.len() <= name.index() {
            self.innermost.resize(name.index() + 1, None);
        }
        let entry = self.entries.len() as u32;
        let outer = self.innermost[name.index()].replace(entry);
        self.entries.push(Entry { name, value, outer });
    }

    /// The point to go back to when the scope starting here ends.
    pub fn mark(&self) -> usize {
        self.entries.len()
    }

    pub fn truncate(&mut self, mark: usize) {
        while self.entries.len() > mark {
            if let Some(entry) = self.entries.pop() {
                self.innermost[entry.name.index()] = entry.outer;
            }
        }
    }

    /// The entries of `name`, innermost first.
    pub fn of(&self, name: StrId) -> impl Iterator<Item = &T> {
        let mut next = self.innermost.get(name.index()).copied().flatten();
        std::iter::from_fn(move || {
            let entry = &self.entries[next? as usize];
            next = entry.outer;
            Some(&entry.value)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_hide_and_bring_back() {
        let (x, y) = (StrId(0), StrId(5));
        let mut names = ScopedNames::default();
        names.add(x, 1);
        let mark = names.mark();
        names.add(x, 2);
        names.add(y, 3);
        assert_eq!(names.of(x).copied().collect::<Vec<_>>(), [2, 1]);
        assert_eq!(names.of(y).copied().collect::<Vec<_>>(), [3]);
        names.truncate(mark);
        assert_eq!(names.of(x).copied().collect::<Vec<_>>(), [1]);
        assert_eq!(names.of(y).next(), None);
        assert_eq!(names.of(StrId(9)).next(), None);
    }
}
