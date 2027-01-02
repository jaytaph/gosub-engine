use crate::testing::tokenizer::{self, FixtureFile, TestSpec};
use test_case::test_case;

#[test_case("contentModelFlags.test")]
#[test_case("domjs.test")]
#[test_case("entities.test")]
#[test_case("escapeFlag.test")]
#[test_case("namedEntities.test")]
#[test_case("numericEntities.test")]
#[test_case("pendingSpecChanges.test")]
#[test_case("test1.test")]
#[test_case("test2.test")]
#[test_case("test3.test")]
#[test_case("test4.test")]
#[test_case("unicodeCharsProblematic.test")]
#[test_case("unicodeChars.test")]
#[test_case("xmlViolation.test")]
fn tokenization(filename: &str) {
    let root = tokenizer::fixture_from_filename(filename).unwrap();

    match root {
        FixtureFile::Tests { tests } => tests.iter().for_each(TestSpec::assert_valid),
        FixtureFile::XmlTests { tests } => tests.iter().for_each(TestSpec::assert_valid_as_xml),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tokenization() {
        tokenization("test1.test");
        tokenization("test2.test");
        tokenization("test3.test");
        tokenization("test4.test");

        tokenization("contentModelFlags.test");
        tokenization("domjs.test");
        tokenization("entities.test");
        tokenization("escapeFlag.test");
        tokenization("namedEntities.test");
        tokenization("numericEntities.test");
        tokenization("pendingSpecChanges.test");
        tokenization("unicodeChars.test");
        tokenization("unicodeCharsProblematic.test");
    }
}
