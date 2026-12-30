//! How a name answers to what's typed of it: `items` finds `order_items`, and so do `oi`, `ordit`
//! and `rder`. A name that begins with what's typed is always the better answer, so the rest only
//! ever come after those.

/// How a name has what's typed in it, the best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum How {
    /// It begins with it.
    Start,
    /// A word in it does: `items` in `order_items`.
    Word,
    /// It's the beginnings of its words, in order: `oi`, `ordit`.
    Words,
    /// It's in the middle of a word: `rder`.
    Inside,
    /// Its letters are there in order, with a few left out: `cstmr` in `customers`.
    Letters,
}

/// What's typed of a name.
pub struct Typed {
    /// In lower case, as names are compared whatever theirs.
    letters: Vec<char>,
    /// Only names that begin with it will do.
    start_only: bool,
}

impl Typed {
    /// `anywhere`: names that have it somewhere else than at their start will do too. A number is
    /// only ever itself (`limit 10`), and a letter alone is in nearly every name.
    pub fn new(text: &str, anywhere: bool) -> Self {
        let letters: Vec<char> = text.chars().map(lower).collect();
        let start_only = !anywhere || letters.len() < 2 || letters[0].is_numeric();
        Self { letters, start_only }
    }

    pub fn starts(&self, name: &str) -> bool {
        let mut name = name.chars();
        self.letters.iter().all(|&letter| name.next().is_some_and(|c| lower(c) == letter))
    }

    /// How `name` has it, or `None`.
    pub fn how(&self, name: &str) -> Option<How> {
        if self.starts(name) {
            return Some(How::Start);
        }
        // Most names haven't even its letters, which is quick to see.
        if self.start_only || !self.has_letters(name) {
            return None;
        }
        let as_written: Vec<char> = name.chars().collect();
        let begins: Vec<bool> = (0..as_written.len()).map(|i| begins_a_word(&as_written, i)).collect();
        let name: Vec<char> = as_written.into_iter().map(lower).collect();
        let at = |i: usize| name[i..].starts_with(&self.letters);
        if (0..name.len()).any(|i| begins[i] && at(i)) {
            Some(How::Word)
        } else if self.is_words_of(&name, &begins) {
            Some(How::Words)
        } else if self.letters.len() < 3 {
            None
        } else if (0..name.len()).any(at) {
            Some(How::Inside)
        } else {
            self.skips_few(&name, &begins).then_some(How::Letters)
        }
    }

    fn has_letters(&self, name: &str) -> bool {
        let mut name = name.chars();
        self.letters.iter().all(|&letter| name.any(|c| lower(c) == letter))
    }

    /// Whether it's made of the beginnings of the name's words, in their order.
    fn is_words_of(&self, name: &[char], begins: &[bool]) -> bool {
        // Where the letters so far can have ended: what's next is there, or a later word's first.
        let mut ends = vec![false; name.len() + 1];
        ends[0] = true;
        for &letter in &self.letters {
            let mut next = vec![false; name.len() + 1];
            let mut any_before = false;
            for i in 0..name.len() {
                any_before |= ends[i];
                next[i + 1] = name[i] == letter && (begins[i] && any_before || i > 0 && ends[i]);
            }
            ends = next;
        }
        ends.contains(&true)
    }

    /// Whether its letters are there in order from the start of a word, leaving out no more than
    /// there are of them.
    fn skips_few(&self, name: &[char], begins: &[bool]) -> bool {
        (0..name.len()).filter(|&i| begins[i] && name[i] == self.letters[0]).any(|from| {
            let mut at = from;
            let found = self.letters.iter().all(|letter| {
                let next = name[at..].iter().position(|c| c == letter);
                at += next.map_or(0, |n| n + 1);
                next.is_some()
            });
            found && at - from <= self.letters.len() * 2
        })
    }
}

fn lower(c: char) -> char {
    if c.is_ascii() { c.to_ascii_lowercase() } else { c.to_lowercase().next().unwrap_or(c) }
}

/// `order_items`, `orderItems` and `shop.orders` have two words each.
fn begins_a_word(name: &[char], i: usize) -> bool {
    let Some(before) = i.checked_sub(1).map(|i| name[i]) else { return true };
    name[i].is_alphanumeric()
        && (!before.is_alphanumeric() || !before.is_uppercase() && name[i].is_uppercase())
}

#[cfg(test)]
mod tests {
    use super::How::{Inside, Letters, Start, Word, Words};
    use super::*;

    fn how(typed: &str, name: &str) -> Option<How> {
        Typed::new(typed, true).how(name)
    }

    #[test]
    fn a_name_is_found_by_its_start_its_words_or_its_letters() {
        for (typed, name, found) in [
            ("ord", "order_items", Some(Start)),
            ("ORD", "order_items", Some(Start)),
            ("", "order_items", Some(Start)),
            ("items", "order_items", Some(Word)),
            ("it", "order_items", Some(Word)),
            ("month", "toStartOfMonth", Some(Word)),
            ("inv", "billing.invoices", Some(Word)),
            ("oi", "order_items", Some(Words)),
            ("ordit", "order_items", Some(Words)),
            ("ua", "user_accounts", Some(Words)),
            ("som", "toStartOfMonth", Some(Words)),
            ("rder", "order_items", Some(Inside)),
            ("cstmr", "customers", Some(Letters)),
            ("custmers", "customers", Some(Letters)),
            // Too much is left out, or it's in another order.
            ("ces", "customer_addresses_old_ones", None),
            ("custmoers", "customers", None),
            ("xyz", "customers", None),
        ] {
            assert_eq!(how(typed, name), found, "{typed} in {name}");
        }
    }

    #[test]
    fn one_letter_two_in_the_middle_and_numbers_only_begin_a_name() {
        assert_eq!(how("i", "order_items"), None);
        assert_eq!(how("rd", "orders"), None);
        assert_eq!(how("10", "top_10"), None);
        assert_eq!(how("2019", "2019_sales"), Some(Start));
        assert_eq!(Typed::new("items", false).how("order_items"), None);
    }

    #[test]
    fn letters_past_ascii_are_compared_in_any_case() {
        assert_eq!(how("ÉTÉ", "été_2026"), Some(Start));
        assert_eq!(how("straße", "haupt_Straße"), Some(Word));
        assert_eq!(how("名", "名前"), Some(Start));
        assert_eq!(how("名前", "顧客_名前"), Some(Word));
    }

    #[test]
    fn the_better_answers_come_first() {
        let mut found = [Letters, Inside, Start, Words, Word];
        found.sort();
        assert_eq!(found, [Start, Word, Words, Inside, Letters]);
    }
}
