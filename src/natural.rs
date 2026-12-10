//! Natural order for file and folder names: `2 Song` before `10 Song`, and
//! letters compared without case.

use std::cmp::Ordering;

fn chunks(s: &str) -> Vec<(bool, String)> {
    let mut out: Vec<(bool, String)> = Vec::new();
    for c in s.chars() {
        let digit = c.is_ascii_digit();
        match out.last_mut() {
            Some((d, run)) if *d == digit => run.push(c),
            _ => out.push((digit, c.to_string())),
        }
    }
    out
}

pub fn compare(a: &str, b: &str) -> Ordering {
    let (ca, cb) = (chunks(a), chunks(b));
    for ((da, ra), (db, rb)) in ca.iter().zip(cb.iter()) {
        let order = match (da, db) {
            (true, true) => {
                let (ta, tb) = (ra.trim_start_matches('0'), rb.trim_start_matches('0'));
                ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb)).then_with(|| ra.len().cmp(&rb.len()))
            }
            _ => ra.to_lowercase().cmp(&rb.to_lowercase()),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    ca.len().cmp(&cb.len()).then_with(|| a.cmp(b))
}

pub fn sort(names: &mut [String]) {
    names.sort_by(|a, b| compare(a, b));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_sort_by_value() {
        let mut names: Vec<String> =
            ["10 Song.mp3", "2 Song.mp3", "p012-2 b.mp3", "p012-10 c.mp3", "P012-1 a.mp3", "b", "A"]
                .map(String::from)
                .to_vec();
        sort(&mut names);
        assert_eq!(names, ["2 Song.mp3", "10 Song.mp3", "A", "b", "P012-1 a.mp3", "p012-2 b.mp3", "p012-10 c.mp3"]);
        assert_eq!(compare("01", "1"), Ordering::Greater);
    }
}
