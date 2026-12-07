use crate::effect::CommitAuthor;

const FIDDLE_NAME: &str = "fiddle";

const FIDDLE_EMAIL: &str = "fiddle@invalid";

const HOOKS_DISABLED: &str = "core.hooksPath=/dev/null";

pub fn committer(author: Option<&CommitAuthor>) -> Vec<String> {
    let (name, email) = match author {
        Some(author) => (author.name.as_str(), author.email.as_str()),
        None => (FIDDLE_NAME, FIDDLE_EMAIL),
    };
    [
        format!("user.name={name}"),
        format!("user.email={email}"),
        HOOKS_DISABLED.to_string(),
    ]
    .into_iter()
    .flat_map(|setting| ["-c".to_string(), setting])
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect::CommitAuthor;

    #[test]
    fn the_committer_names_the_author_and_disables_hooks() {
        let author = CommitAuthor {
            name: "Ada".to_string(),
            email: "ada@example.invalid".to_string(),
        };
        assert_eq!(
            committer(Some(&author)),
            vec![
                "-c",
                "user.name=Ada",
                "-c",
                "user.email=ada@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
            ]
        );
        assert_eq!(committer(None)[1], "user.name=fiddle");
        assert_eq!(committer(None)[3], "user.email=fiddle@invalid");
    }
}
