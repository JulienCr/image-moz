//! Audio and video on macOS: not available yet.

mod engine;
pub(super) mod reader;

pub(super) use engine::{Event, run};

const NOT_YET: &str = "Lecture pas encore disponible sur Mac";

#[cfg(test)]
mod tests {
    use crate::media::fixture;

    #[test]
    fn media_says_it_is_not_available_yet() {
        let error = crate::formats::decode(&fixture("h264_aac.mp4")).err().unwrap();
        assert_eq!(error.to_string(), "Lecture pas encore disponible sur Mac");
    }
}
