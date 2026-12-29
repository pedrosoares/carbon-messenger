//! GitHub's webhook requests on a webhook address (ticket #36): signature
//! verification and turning `push`, `pull_request` and `issues` payloads into
//! readable messages.

use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;

/// The header naming the event; its presence marks a request as GitHub's.
pub const EVENT_HEADER: &str = "x-github-event";

/// The header carrying `sha256=<hex HMAC of the body>`.
pub const SIGNATURE_HEADER: &str = "x-hub-signature-256";

/// At most this many commits are listed in a push message.
const MAX_COMMITS: usize = 5;

/// The longest title or commit subject shown, in characters.
const MAX_LINE_CHARS: usize = 120;

/// Whether `signature` (the value of [`SIGNATURE_HEADER`]) is the HMAC-SHA256
/// of `body` under `secret`. Compared in constant time.
pub fn verify_signature(secret: &str, body: &[u8], signature: Option<&str>) -> bool {
    let Some(expected) = signature
        .and_then(|s| s.strip_prefix("sha256="))
        .and_then(|h| hex::decode(h).ok())
    else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Deserialize)]
struct User {
    login: String,
}

#[derive(Deserialize)]
struct Commit {
    id: String,
    message: String,
}

#[derive(Deserialize)]
struct Push {
    repository: Repository,
    sender: User,
    #[serde(rename = "ref")]
    git_ref: String,
    compare: String,
    #[serde(default)]
    created: bool,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    forced: bool,
    #[serde(default)]
    commits: Vec<Commit>,
    head_commit: Option<Commit>,
}

#[derive(Deserialize)]
struct Item {
    number: u64,
    title: String,
    html_url: String,
    #[serde(default)]
    merged: bool,
}

#[derive(Deserialize)]
struct PullRequestEvent {
    action: String,
    repository: Repository,
    sender: User,
    pull_request: Item,
}

#[derive(Deserialize)]
struct IssuesEvent {
    action: String,
    repository: Repository,
    sender: User,
    issue: Item,
}

/// The message for one GitHub event: `None` for an event this server does not
/// post about, an error when a supported event's payload cannot be read.
///
/// The link comes right after the first line, so shortening a long message to
/// the length limit never cuts it off.
pub fn message_for(event: &str, body: &[u8]) -> Result<Option<String>, serde_json::Error> {
    Ok(Some(match event {
        "push" => push_message(serde_json::from_slice(body)?),
        "pull_request" => {
            let e: PullRequestEvent = serde_json::from_slice(body)?;
            let action = match e.action.as_str() {
                "closed" if e.pull_request.merged => "merged",
                "synchronize" => "updated",
                other => other,
            };
            item_message(
                &e.repository,
                &e.sender,
                action,
                "pull request",
                &e.pull_request,
            )
        }
        "issues" => {
            let e: IssuesEvent = serde_json::from_slice(body)?;
            item_message(&e.repository, &e.sender, &e.action, "issue", &e.issue)
        }
        _ => return Ok(None),
    }))
}

fn item_message(repo: &Repository, sender: &User, action: &str, kind: &str, item: &Item) -> String {
    format!(
        "[{}] {} {} {kind} #{}: {}\n{}",
        repo.full_name,
        sender.login,
        action.replace('_', " "),
        item.number,
        first_line(&item.title),
        item.html_url
    )
}

fn push_message(push: Push) -> String {
    let (kind, name) = if let Some(tag) = push.git_ref.strip_prefix("refs/tags/") {
        ("tag", tag)
    } else {
        let branch = push.git_ref.strip_prefix("refs/heads/");
        ("branch", branch.unwrap_or(&push.git_ref))
    };

    let count = push.commits.len();
    let what = if push.deleted {
        format!("deleted {kind} {name}")
    } else if kind == "tag" {
        format!("pushed tag {name}")
    } else if count == 0 && push.created {
        format!("created branch {name}")
    } else {
        let verb = if push.forced {
            "force-pushed"
        } else {
            "pushed"
        };
        let plural = if count == 1 { "" } else { "s" };
        format!("{verb} {count} commit{plural} to {name}")
    };

    let mut out = format!(
        "[{}] {} {what}\n{}",
        push.repository.full_name, push.sender.login, push.compare
    );

    // A new tag or branch carries no commits of its own: show where it points.
    let commits = if push.commits.is_empty() && !push.deleted {
        push.head_commit.as_slice()
    } else {
        push.commits.as_slice()
    };
    for commit in commits.iter().take(MAX_COMMITS) {
        let short: String = commit.id.chars().take(7).collect();
        out.push_str(&format!("\n• {short} {}", first_line(&commit.message)));
    }
    if commits.len() > MAX_COMMITS {
        out.push_str(&format!("\n… and {} more", commits.len() - MAX_COMMITS));
    }
    out
}

/// The first line of `text`, shortened to [`MAX_LINE_CHARS`].
fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example from GitHub's "Validating webhook deliveries" guide.
    #[test]
    fn signature_matches_githubs_documented_example() {
        let secret = "It's a Secret to Everybody";
        let signature = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        assert!(verify_signature(secret, b"Hello, World!", Some(signature)));
        assert!(!verify_signature(secret, b"Hello, World?", Some(signature)));
        assert!(!verify_signature(secret, b"Hello, World!", None));
        assert!(!verify_signature(secret, b"Hello, World!", Some("sha256=")));
    }
}
