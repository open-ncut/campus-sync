use crate::driver::UnifiedPost;
use serde_json::{Value, json};
use std::borrow::Cow;

pub(super) fn format_post_text(post: &UnifiedPost) -> (String, Option<String>) {
    let mut parts = Vec::new();
    if let Some(title) = &post.title {
        let title = title.trim();
        if !title.is_empty() && !post.content.trim().starts_with(title) {
            parts.push(format!("【{title}】"));
        }
    }
    let body = post.content.trim();
    if !body.is_empty() {
        parts.push(body.to_owned());
    }

    append_source_tags(parts.join("\n"), post.tags.iter().map(String::as_str))
}

fn append_source_tags<'a>(
    mut text: String,
    tags: impl IntoIterator<Item = &'a str>,
) -> (String, Option<String>) {
    let mut facets = inline_tag_facets(&text);
    let mut separator = if text.is_empty() { "" } else { "\n" };
    for tag in tags {
        let tag = tag.trim().trim_start_matches(['#', '＃']).trim_start();
        if tag.is_empty() {
            continue;
        }
        text.push_str(separator);
        let start = text.len();
        text.push('#');
        text.push_str(tag);
        if tag.chars().count() <= 64 && !tag.chars().any(char::is_control) {
            facets.push(tag_facet(start, text.len(), tag));
        }
        separator = " ";
    }
    (text, serialize_facets(facets))
}

pub(super) fn legacy_post_text(text: &str, has_topic: bool) -> (Cow<'_, str>, Option<String>) {
    // The old writer appended source tags as a final line of `#name #name`.
    let (body, footer) = text.rsplit_once('\n').unwrap_or(("", text));
    let Some(tags) = footer.strip_prefix('#').filter(|_| has_topic) else {
        return (
            Cow::Borrowed(text),
            serialize_facets(inline_tag_facets(text)),
        );
    };
    let (text, facets) = append_source_tags(body.to_owned(), tags.split(" #"));
    (Cow::Owned(text), facets)
}

pub(super) struct CommentText<'a> {
    pub text: &'a str,
    pub facets_json: Option<String>,
}

impl<'a> CommentText<'a> {
    pub(super) fn from_source(text: &'a str, reply_to: Option<&str>) -> Self {
        match reply_to.map(str::trim).filter(|name| !name.is_empty()) {
            Some(name) => Self::from_body(without_reply_prefixes(text, name)),
            None => Self::from_legacy(text),
        }
    }

    pub(super) fn from_legacy(text: &'a str) -> Self {
        let Some(tail) = after_reply_marker(text) else {
            return Self::from_body(text);
        };
        let line = tail.split(['\r', '\n']).next().unwrap_or_default();
        let canonical = text.strip_prefix("回复 @") == Some(tail);
        let colon = if canonical {
            // Prefer the old writer's separator for names containing a colon.
            line.find(": ").or_else(|| line.find([':', '：']))
        } else {
            line.find([':', '：'])
        };
        let Some(colon) = colon else {
            // The old writer stored image-only replies as a single recipient line.
            return Self::from_body(if canonical && line == tail { "" } else { text });
        };
        let name = line[..colon].trim();
        if name.is_empty() {
            return Self::from_body(text);
        }

        let separator = &tail[colon..];
        let canonical_body = separator.strip_prefix(": ").filter(|_| canonical);
        let body = canonical_body.unwrap_or_else(|| {
            separator
                .strip_prefix([':', '：'])
                .unwrap_or_default()
                .trim_start_matches(horizontal_space)
        });
        Self::from_body(without_reply_prefixes(body, name))
    }

    fn from_body(text: &'a str) -> Self {
        Self {
            text,
            facets_json: serialize_facets(inline_tag_facets(text)),
        }
    }
}

fn after_reply_marker(text: &str) -> Option<&str> {
    let text = text.trim_start_matches(horizontal_space);
    text.strip_prefix("回复")
        .or_else(|| text.strip_prefix("回覆"))?
        .trim_start_matches(horizontal_space)
        .strip_prefix(['@', '＠'])
        .map(|tail| tail.trim_start_matches(horizontal_space))
}

fn horizontal_space(ch: char) -> bool {
    ch.is_whitespace() && !matches!(ch, '\r' | '\n')
}

fn without_reply_prefixes<'a>(mut text: &'a str, name: &str) -> &'a str {
    while let Some(tail) = after_reply_marker(text).and_then(|tail| tail.strip_prefix(name)) {
        let tail = tail.trim_start_matches(horizontal_space);
        if tail.is_empty() {
            return tail;
        }
        let Some(body) = tail.strip_prefix([':', '：']) else {
            break;
        };
        text = body.trim_start_matches(horizontal_space);
    }
    text
}

fn inline_tag_facets(body: &str) -> Vec<Value> {
    let mut facets = Vec::new();
    let mut consumed = 0;
    for (start, marker) in body.match_indices(['#', '＃']) {
        if start < consumed {
            continue;
        }

        let name_start = start + marker.len();
        let tail = &body[name_start..];
        let name_end = tail
            .find(|ch: char| !(ch.is_alphanumeric() || matches!(ch, '_' | '-')))
            .unwrap_or(tail.len());
        let name = &tail[..name_end];
        if !name.chars().any(char::is_alphanumeric)
            || name.chars().count() > 64
            || in_url(&body[..start])
        {
            continue;
        }

        consumed = name_start + name_end;
        // Imported comments can use a closing hash, even mid-sentence.
        if body[consumed..].starts_with(marker) {
            consumed += marker.len();
        }
        facets.push(tag_facet(start, consumed, name));
    }
    facets
}

fn tag_facet(start: usize, end: usize, name: &str) -> Value {
    json!({
        "index": { "byteStart": start, "byteEnd": end },
        "features": [{ "$type": "app.bsky.richtext.facet#tag", "tag": name }]
    })
}

fn serialize_facets(facets: Vec<Value>) -> Option<String> {
    (!facets.is_empty()).then(|| Value::Array(facets).to_string())
}

fn in_url(before_marker: &str) -> bool {
    let token = before_marker
        .rsplit(|ch: char| ch.is_whitespace() || "，。；！？、".contains(ch))
        .next()
        .unwrap_or_default();
    token.contains("://")
        || token
            .trim_start_matches(['(', '[', '（'])
            .starts_with("www.")
}

#[cfg(test)]
mod tests {
    use super::CommentText;
    use serde_json::Value;

    #[test]
    fn removes_reply_prefixes_for_the_recipient() {
        for source in [
            "正文",
            "回复@张 三：正文",
            "回复 ＠张 三: 回覆 @张 三：正文",
        ] {
            assert_eq!(
                CommentText::from_source(source, Some(" 张 三 ")).text,
                "正文"
            );
        }
        assert_eq!(
            CommentText::from_source("回复@张 三", Some("张 三")).text,
            ""
        );
        assert_eq!(
            CommentText::from_source("回复@张 三丰：正文", Some("张 三")).text,
            "回复@张 三丰：正文"
        );
        assert_eq!(
            CommentText::from_source("回复@张 三：正文", None).text,
            "正文"
        );
        assert_eq!(CommentText::from_legacy("回复 @张 三").text, "");
        assert_eq!(
            CommentText::from_legacy("回复 @张 三: 多行\n  正文").text,
            "多行\n  正文"
        );
    }

    #[test]
    fn tags_use_utf8_byte_ranges_in_the_clean_reply_body() {
        let comment = CommentText::from_source(
            "回复＠同学#甲：🦊看#失物招领#吧，＃校园_生活 https://example.org/#fragment",
            Some("同学#甲"),
        );
        assert!(comment.text.starts_with("🦊看#"));
        let facets: Vec<Value> =
            serde_json::from_str(comment.facets_json.as_deref().unwrap()).unwrap();
        let tags: Vec<_> = facets
            .iter()
            .map(|facet| {
                let start = facet["index"]["byteStart"].as_u64().unwrap() as usize;
                let end = facet["index"]["byteEnd"].as_u64().unwrap() as usize;
                let feature = &facet["features"][0];
                assert_eq!(feature["$type"], "app.bsky.richtext.facet#tag");
                (&comment.text[start..end], feature["tag"].as_str().unwrap())
            })
            .collect();
        assert_eq!(
            tags,
            [("#失物招领#", "失物招领"), ("＃校园_生活", "校园_生活")]
        );
        assert!(
            CommentText::from_legacy("回复 @同学#甲")
                .facets_json
                .is_none()
        );
        assert!(
            CommentText::from_legacy("回复@同学 期待#校园生活")
                .facets_json
                .is_some()
        );
    }
}
