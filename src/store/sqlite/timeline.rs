use super::SqliteStore;
use super::ops::{DIGEST_SOURCE, DIGEST_TIME};
use super::types::StoredImage;
use crate::config::DriverKind;
use crate::store::cid::{cid_from_bytes, is_raw_cid};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, Row, params};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventRules {
    #[serde(default)]
    events: Vec<ConfirmedEvent>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmedEvent {
    id: String,
    title: String,
    posts: Vec<String>,
}

impl EventRules {
    pub fn into_post_uris(self, id: &str) -> Result<Vec<String>> {
        let mut matches = self.events.into_iter().filter(|event| event.id == id);
        let event = matches
            .next()
            .with_context(|| format!("unknown event {id}"))?;
        ensure!(matches.next().is_none(), "duplicate event ID {id}");
        ensure!(!event.posts.is_empty(), "event {id} has no posts");
        Ok(event.posts)
    }

    fn assignments(&self, conn: &Connection) -> Result<BTreeMap<String, usize>> {
        let mut ids = BTreeSet::new();
        let mut rule_uris = BTreeSet::new();
        let mut posts = BTreeMap::new();
        // The server rewrites previous redirect targets on each rehome.
        let mut resolve = conn.prepare(
            "SELECT coalesce((SELECT new_uri FROM uri_redirects WHERE old_uri = ?1), ?1)",
        )?;
        for (index, event) in self.events.iter().enumerate() {
            ensure!(
                !event.id.is_empty()
                    && event
                        .id
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "invalid event ID {:?}: use lowercase letters, digits and hyphens",
                event.id
            );
            ensure!(ids.insert(&event.id), "duplicate event ID {}", event.id);
            ensure!(
                !event.title.trim().is_empty() && !event.title.chars().any(char::is_control),
                "event {} needs a single-line title",
                event.id
            );
            ensure!(!event.posts.is_empty(), "event {} has no posts", event.id);
            for uri in &event.posts {
                ensure!(
                    uri.strip_prefix("at://")
                        .and_then(|rest| rest.split_once("/app.bsky.feed.post/"))
                        .is_some_and(|(actor, rkey)| {
                            !actor.is_empty()
                                && !actor.contains('/')
                                && !rkey.is_empty()
                                && !rkey.contains('/')
                                && !uri.chars().any(char::is_whitespace)
                        }),
                    "invalid post URI {uri:?} in event {}",
                    event.id
                );
                ensure!(
                    rule_uris.insert(uri),
                    "post {uri} is assigned more than once"
                );
                let canonical: String = resolve.query_row([uri], |row| row.get(0))?;
                if let Some(previous) = posts.insert(canonical.clone(), index) {
                    ensure!(
                        previous == index,
                        "post {canonical} is assigned to both {} and {}",
                        self.events[previous].id,
                        event.id
                    );
                }
            }
        }
        Ok(posts)
    }
}

#[derive(Debug, Serialize)]
pub struct TimelineReport {
    pub hours: i64,
    pub source_key: Option<String>,
    pub events: Vec<TimelineEvent>,
    pub suggestions: Vec<TimelineSuggestion>,
}

#[derive(Debug, Serialize)]
pub struct TimelineEvent {
    pub id: String,
    pub confirmed: bool,
    pub title: String,
    pub updates: Vec<TimelineUpdate>,
}

#[derive(Debug, Serialize)]
pub struct TimelineUpdate {
    pub text: String,
    pub image_cids: Vec<String>,
    pub sources: Vec<TimelineSource>,
    #[serde(skip)]
    campus: Option<CampusId>,
}

impl TimelineUpdate {
    fn original(&self) -> &TimelineSource {
        &self.sources[0]
    }

    fn from_posts(posts: Vec<Candidate>) -> Self {
        let mut posts = posts.into_iter();
        let first = posts.next().expect("a stage contains at least one post");
        Self {
            text: first.text,
            image_cids: first.image_cids,
            sources: std::iter::once(first.source)
                .chain(posts.map(|post| post.source))
                .collect(),
            campus: first.campus,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TimelineSource {
    pub uri: String,
    pub platform: String,
    pub source_key: Option<String>,
    pub created_at: String,
    #[serde(skip)]
    time: f64,
    #[serde(skip)]
    recent: bool,
}

impl TimelineSource {
    fn chronology(&self, other: &Self) -> Ordering {
        self.time
            .total_cmp(&other.time)
            .then_with(|| self.uri.cmp(&other.uri))
    }
}

impl TimelineEvent {
    fn latest_time(&self) -> f64 {
        self.updates
            .last()
            .expect("an event contains at least one update")
            .original()
            .time
    }
}

#[derive(Debug, Serialize)]
pub struct TimelineSuggestion {
    pub event_ids: Vec<String>,
    pub evidence: MatchEvidence,
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MatchEvidence {
    SharedImage { cid: String },
    SharedText { digest: String },
}

#[derive(Debug, Clone, Copy, Eq, Ord, PartialEq, PartialOrd, Serialize)]
enum CampusId {
    Ncut,
    PlatformSchool {
        platform: &'static str,
        school_id: u64,
    },
}

impl CampusId {
    fn from_origin(platform: &str, school_id: Option<i64>) -> Option<Self> {
        let driver = platform.parse::<DriverKind>().ok()?;
        let school_id = u64::try_from(school_id?).ok()?;
        match (driver, school_id) {
            (DriverKind::Dlxy, dlxy_reader::DEFAULT_SCHOOL_ID)
            | (DriverKind::Xym, xym_reader::DEFAULT_SCHOOL_ID) => Some(Self::Ncut),
            _ => Some(Self::PlatformSchool {
                platform: driver.as_str(),
                school_id,
            }),
        }
    }
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
enum DuplicateKey {
    Content {
        campus: CampusId,
        text: String,
        image_cids: Vec<String>,
    },
    Post(String),
}

struct Candidate {
    source: TimelineSource,
    campus: Option<CampusId>,
    text: String,
    image_cids: Vec<String>,
}

#[derive(Default)]
struct StagePosts {
    selected: Vec<(Option<usize>, Candidate)>,
    // Unlisted historical copies only contribute the earliest verifiable source.
    oldest_unlisted: Option<Candidate>,
}

impl Candidate {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let platform: String = row.get("source")?;
        let campus = CampusId::from_origin(&platform, row.get("school_id")?);
        let images: String = row.get("images_json")?;
        let mut image_cids = serde_json::from_str::<Vec<StoredImage>>(&images)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|image| image.cid)
            .filter(|cid| is_raw_cid(cid))
            .collect::<Vec<_>>();
        image_cids.sort_unstable();
        image_cids.dedup();
        Ok(Self {
            source: TimelineSource {
                uri: row.get("uri")?,
                platform,
                source_key: row.get("source_key")?,
                created_at: row.get("created_at")?,
                time: row.get("time")?,
                recent: row.get("recent")?,
            },
            campus,
            text: row.get("text")?,
            image_cids,
        })
    }

    fn duplicate_key(&self, text: Cow<'_, str>) -> DuplicateKey {
        // Common short text such as “求拼车” is weak evidence without an attachment.
        if let Some(campus) = self.campus
            && (!self.image_cids.is_empty() || long_enough_to_match(&text))
        {
            DuplicateKey::Content {
                campus,
                text: text.into_owned(),
                image_cids: self.image_cids.clone(),
            }
        } else {
            DuplicateKey::Post(self.source.uri.clone())
        }
    }
}

fn normalize_text(text: &str) -> Cow<'_, str> {
    let text = text.trim();
    if text.contains("  ") || text.contains(|ch: char| ch != ' ' && ch.is_whitespace()) {
        Cow::Owned(text.split_whitespace().collect::<Vec<_>>().join(" "))
    } else {
        Cow::Borrowed(text)
    }
}

fn long_enough_to_match(text: &str) -> bool {
    const MIN_CHARS: usize = 12;
    text.chars().nth(MIN_CHARS - 1).is_some()
}

impl SqliteStore {
    pub fn collect_event_timeline(
        &self,
        hours: i64,
        limit: usize,
        source_key: Option<&str>,
        rules: &EventRules,
    ) -> Result<TimelineReport> {
        ensure!(
            hours > 0 && limit > 0,
            "timeline hours and limit must be positive"
        );
        let end = chrono::Utc::now().to_rfc3339();
        let groups = self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let assignments = rules.assignments(&tx)?;
            let groups = load_stages(&tx, &end, hours, source_key, &assignments)?;
            tx.commit()?;
            Ok(groups)
        })?;
        let events = build_events(groups, rules, limit)?;
        let suggestions = suggest_related_events(&events);
        Ok(TimelineReport {
            hours,
            source_key: source_key.map(str::to_owned),
            events,
            suggestions,
        })
    }
}

fn load_stages(
    conn: &Connection,
    end: &str,
    hours: i64,
    source_key: Option<&str>,
    assignments: &BTreeMap<String, usize>,
) -> Result<BTreeMap<DuplicateKey, StagePosts>> {
    let columns = "p.uri, p.text, p.source, p.source_key,
                coalesce(p.school_id, s.school_id) AS school_id, p.images_json,
                p.created_at, julianday(p.created_at) AS time";
    let source_join =
        "LEFT JOIN sync_sources s ON s.source_key = p.source_key AND s.driver = p.source";
    let mut stmt = conn.prepare(&format!(
        "WITH selected(uri) AS (
             SELECT p.uri FROM posts p
              WHERE p.reply_parent_uri IS NULL AND {DIGEST_TIME} AND {DIGEST_SOURCE}
             UNION SELECT value FROM json_each(?4)
         )
         SELECT {columns}, ({DIGEST_TIME}) AS recent
           FROM selected CROSS JOIN posts p USING (uri) {source_join}
          WHERE p.reply_parent_uri IS NULL AND julianday(p.created_at) <= julianday(?1)
            AND {DIGEST_SOURCE}
          ORDER BY time, p.uri"
    ))?;
    let confirmed = serde_json::to_string(&assignments.keys().collect::<Vec<_>>())?;
    let args = params![end, hours, source_key, confirmed];
    let mut groups = BTreeMap::<DuplicateKey, StagePosts>::new();
    let mut has_recent = false;
    for post in stmt.query_map(args, Candidate::from_row)? {
        let post = post?;
        has_recent |= post.source.recent;
        let owner = assignments.get(&post.source.uri).copied();
        groups
            .entry(post.duplicate_key(normalize_text(&post.text)))
            .or_default()
            .selected
            .push((owner, post));
    }

    if !has_recent {
        return Ok(groups);
    }
    let texts: BTreeSet<_> = groups
        .keys()
        .filter_map(|key| match key {
            DuplicateKey::Content { text, .. } => Some(text.clone()),
            DuplicateKey::Post(_) => None,
        })
        .collect();
    if texts.is_empty() {
        return Ok(groups);
    }
    // The archive has no normalized-content index. Scan older roots once, decoding
    // their attachments only for texts that could belong to a selected stage.
    let mut history = conn.prepare(&format!(
        "SELECT {columns}, 0 AS recent FROM posts p {source_join}
          WHERE p.reply_parent_uri IS NULL AND julianday(p.created_at) < julianday(?1) - ?2 / 24.0
            AND {DIGEST_SOURCE} AND p.uri NOT IN (SELECT value FROM json_each(?4))"
    ))?;
    let mut rows = history.query(args)?;
    while let Some(row) = rows.next()? {
        let text = normalize_text(row.get_ref("text")?.as_str()?);
        if texts.contains(text.as_ref()) {
            let post = Candidate::from_row(row)?;
            if let Some(stage) = groups.get_mut(&post.duplicate_key(text)) {
                stage.consider_original(post);
            }
        }
    }
    Ok(groups)
}

impl StagePosts {
    fn consider_original(&mut self, post: Candidate) {
        if self
            .oldest_unlisted
            .as_ref()
            .is_none_or(|old| post.source.chronology(&old.source).is_lt())
        {
            self.oldest_unlisted = Some(post);
        }
    }

    fn into_updates(self) -> impl Iterator<Item = (Option<usize>, TimelineUpdate)> {
        // An unassigned post can inherit the one agreed owner of this duplicate stage.
        let mut owners = self.selected.iter().filter_map(|(owner, _)| *owner);
        let inferred = owners
            .next()
            .filter(|first| owners.all(|owner| owner == *first));
        let mut partitions = BTreeMap::<Option<usize>, Vec<_>>::new();
        for (owner, post) in self.selected {
            partitions.entry(owner.or(inferred)).or_default().push(post);
        }
        if let Some(original) = self.oldest_unlisted
            && let Some(posts) = partitions.get_mut(&inferred)
            && original.source.chronology(&posts[0].source).is_lt()
        {
            posts.insert(0, original);
        }
        partitions
            .into_iter()
            .map(|(owner, posts)| (owner, TimelineUpdate::from_posts(posts)))
    }
}

fn build_events(
    groups: BTreeMap<DuplicateKey, StagePosts>,
    rules: &EventRules,
    limit: usize,
) -> Result<Vec<TimelineEvent>> {
    let mut confirmed: Vec<_> = rules.events.iter().map(|_| Vec::new()).collect();
    let mut events = Vec::new();
    for (key, stage) in groups {
        for (owner, update) in stage.into_updates() {
            if let Some(owner) = owner {
                confirmed[owner].push(update);
            } else if update.original().recent {
                events.push(automatic_event(&key, update)?);
            }
        }
    }

    for (rule, mut updates) in rules.events.iter().zip(confirmed) {
        if !updates.iter().any(|update| update.original().recent) {
            continue;
        }
        let campuses = updates
            .iter()
            .filter_map(|update| update.campus.as_ref())
            .collect::<BTreeSet<_>>();
        if campuses.len() > 1 {
            bail!("event {} includes posts from different campuses", rule.id);
        }
        updates.sort_by(|left, right| left.original().chronology(right.original()));
        events.push(TimelineEvent {
            id: rule.id.clone(),
            confirmed: true,
            title: rule.title.trim().to_owned(),
            updates,
        });
    }
    events.sort_by(|left, right| {
        right
            .latest_time()
            .total_cmp(&left.latest_time())
            .then_with(|| left.id.cmp(&right.id))
    });
    events.truncate(limit);
    Ok(events)
}

fn automatic_event(key: &DuplicateKey, update: TimelineUpdate) -> Result<TimelineEvent> {
    let id = cid_from_bytes(&serde_json::to_vec(key)?);
    // A colon keeps generated IDs disjoint from confirmed IDs.
    Ok(TimelineEvent {
        id: format!("auto:{id}"),
        confirmed: false,
        title: update
            .text
            .lines()
            .find(|line| !line.trim().is_empty())
            .map_or_else(
                || "图片动态".to_owned(),
                |line| line.trim().chars().take(72).collect(),
            ),
        updates: vec![update],
    })
}

fn suggest_related_events(events: &[TimelineEvent]) -> Vec<TimelineSuggestion> {
    let mut matches = BTreeMap::<_, BTreeSet<_>>::new();
    for event in events {
        for update in &event.updates {
            if let Some(campus) = update.campus {
                for cid in &update.image_cids {
                    matches
                        .entry((campus, MatchEvidence::SharedImage { cid: cid.clone() }))
                        .or_default()
                        .insert(&event.id);
                }
                let text = normalize_text(&update.text);
                if long_enough_to_match(&text) {
                    let digest = cid_from_bytes(text.as_bytes());
                    matches
                        .entry((campus, MatchEvidence::SharedText { digest }))
                        .or_default()
                        .insert(&event.id);
                }
            }
        }
    }
    matches
        .into_iter()
        .filter_map(|((_, evidence), events)| {
            (events.len() > 1).then(|| TimelineSuggestion {
                event_ids: events.into_iter().cloned().collect(),
                evidence,
            })
        })
        .collect()
}
