use crate::store::SqliteStore;
use crate::store::archive::{ExportedBlob, ExportedPost, image_cids};
use crate::store::cid::{cid_from_sha256, is_raw_cid};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write as _};
use std::path::Path;
use tar::{Archive, Builder, Entry, Header};
use tempfile::NamedTempFile;

const PACK_VERSION: u32 = 1;
const MANIFEST_PATH: &str = "manifest.json";
const MARKDOWN_PATH: &str = "posts.md";
const DOCUMENT_HEADING: &str = "# 校园资料包\n\n";

#[derive(Clone, Copy, Default)]
pub struct PackSelection<'a> {
    pub source: Option<&'a str>,
    pub posts: &'a [String],
}

#[derive(Debug, Serialize)]
pub struct PackSummary {
    pub manifest_sha256: String,
    pub base_manifest_sha256: Option<String>,
    pub posts: usize,
    pub attachments: usize,
    pub included_attachments: usize,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    base_manifest_sha256: Option<String>,
    posts: BTreeMap<String, PackedPost>,
    attachments: BTreeMap<String, Attachment>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PackedPost {
    sha256: String,
    size: u64,
    attachments: BTreeSet<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Attachment {
    mime_type: String,
    size: u64,
    included: bool,
}

impl Attachment {
    fn image_extension(&self) -> Option<&'static str> {
        match self.mime_type.as_str() {
            "image/jpeg" => Some("jpg"),
            "image/png" => Some("png"),
            "image/gif" => Some("gif"),
            "image/webp" => Some("webp"),
            _ => None,
        }
    }

    fn filename(&self, cid: &str) -> String {
        let extension = self.image_extension().unwrap_or("bin");
        format!("images/{cid}.{extension}")
    }
}

struct VerifiedPack {
    manifest: Manifest,
    manifest_sha256: String,
}

impl VerifiedPack {
    fn into_summary(self) -> PackSummary {
        PackSummary {
            manifest_sha256: self.manifest_sha256,
            base_manifest_sha256: self.manifest.base_manifest_sha256,
            posts: self.manifest.posts.len(),
            attachments: self.manifest.attachments.len(),
            included_attachments: self
                .manifest
                .attachments
                .values()
                .filter(|blob| blob.included)
                .count(),
        }
    }
}

/// Create a TAR archive with a complete Markdown snapshot and content-addressed attachments.
/// Given a previous archive, carry only attachment CIDs absent from its manifest.
pub fn create_pack(
    store: &SqliteStore,
    output: &Path,
    selection: PackSelection<'_>,
    base: Option<&Path>,
) -> Result<PackSummary> {
    let base = base.map(read_pack).transpose()?;
    let (posts, blobs) = store.collect_pack_posts(selection.source, selection.posts)?;
    let attachments = select_attachments(&blobs, base.as_ref())?;
    let (markdown, posts) = render_posts(posts, &attachments)?;
    let manifest = Manifest {
        version: PACK_VERSION,
        base_manifest_sha256: base.as_ref().map(|pack| pack.manifest_sha256.clone()),
        posts,
        attachments,
    };

    let parent = output
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    write_archive(tmp.as_file_mut(), &manifest, &markdown, &blobs)?;
    // Verify the completed archive before publishing it, including the bytes read
    // from the blob directory, which lives outside the SQLite snapshot.
    let verified = read_pack(tmp.path())?;
    check_base(&verified, base.as_ref())?;
    tmp.persist_noclobber(output)
        .with_context(|| format!("could not publish pack {}", output.display()))?;
    Ok(verified.into_summary())
}

/// Verify the archive's Markdown and attachment bytes and compare an increment with
/// its immediate base manifest. Verify each earlier archive to check a chain's bytes.
pub fn verify_pack(input: &Path, base: Option<&Path>) -> Result<PackSummary> {
    let pack = read_pack(input)?;
    let base = base.map(read_pack).transpose()?;
    check_base(&pack, base.as_ref())?;
    Ok(pack.into_summary())
}

fn select_attachments(
    blobs: &BTreeMap<String, ExportedBlob>,
    base: Option<&VerifiedPack>,
) -> Result<BTreeMap<String, Attachment>> {
    blobs
        .iter()
        .map(|(cid, blob)| {
            let previous = base.and_then(|pack| pack.manifest.attachments.get(cid));
            ensure!(
                previous.is_none_or(|entry| blob.size == entry.size),
                "attachment {cid} has a different size in the base pack"
            );
            // Keep the filename of inherited CIDs stable even if MIME metadata changed.
            let mime_type = previous
                .map_or(&blob.mime_type, |entry| &entry.mime_type)
                .clone();
            Ok((
                cid.clone(),
                Attachment {
                    mime_type,
                    size: blob.size,
                    included: previous.is_none(),
                },
            ))
        })
        .collect()
}

fn render_posts(
    mut posts: Vec<ExportedPost>,
    attachments: &BTreeMap<String, Attachment>,
) -> Result<(String, BTreeMap<String, PackedPost>)> {
    posts.sort_unstable_by(|left, right| left.uri.cmp(&right.uri));
    let mut markdown = DOCUMENT_HEADING.to_owned();
    let mut entries = BTreeMap::new();
    for post in posts {
        let start = markdown.len();
        let mut cids = BTreeSet::new();
        writeln!(markdown, "## 帖子\n")?;
        literal_block(
            &mut markdown,
            &format!(
                "{} · {} · {}\n{}",
                post.author_display_name
                    .as_deref()
                    .unwrap_or(&post.author_handle),
                post.created_at,
                post.source_key.as_deref().unwrap_or(&post.source),
                post.uri,
            ),
        );
        render_content(
            &mut markdown,
            &post.text,
            &post.images,
            attachments,
            &mut cids,
        )?;
        for comment in post.comments {
            writeln!(markdown, "### 回复\n")?;
            literal_block(
                &mut markdown,
                &format!(
                    "{} · {}\n{}\n回复于 {}",
                    comment
                        .author_display_name
                        .as_deref()
                        .unwrap_or(&comment.author_handle),
                    comment.created_at,
                    comment.uri,
                    comment.reply_parent_uri.as_deref().unwrap_or(&post.uri),
                ),
            );
            render_content(
                &mut markdown,
                &comment.text,
                &comment.images,
                attachments,
                &mut cids,
            )?;
        }
        let document = &markdown.as_bytes()[start..];
        entries.insert(
            post.uri,
            PackedPost {
                sha256: hex::encode(Sha256::digest(document)),
                size: document.len() as u64,
                attachments: cids,
            },
        );
    }
    Ok((markdown, entries))
}

fn literal_block(output: &mut String, text: &str) {
    for line in text.lines().flat_map(|line| line.split('\r')) {
        output.push_str("    ");
        output.push_str(line);
        output.push('\n');
    }
    output.push('\n');
}

fn render_content(
    markdown: &mut String,
    text: &str,
    images: &serde_json::Value,
    attachments: &BTreeMap<String, Attachment>,
    cids: &mut BTreeSet<String>,
) -> Result<()> {
    literal_block(markdown, text);
    for cid in image_cids(images) {
        let attachment = &attachments[cid];
        let filename = attachment.filename(cid);
        if attachment.image_extension().is_some() {
            writeln!(markdown, "![附件]({filename})\n")?;
        } else {
            writeln!(markdown, "[附件]({filename})\n")?;
        }
        cids.insert(cid.to_owned());
    }
    Ok(())
}

fn write_archive(
    output: &mut File,
    manifest: &Manifest,
    markdown: &str,
    blobs: &BTreeMap<String, ExportedBlob>,
) -> Result<()> {
    let manifest_bytes = serde_json::to_vec_pretty(manifest)?;
    let mut archive = Builder::new(BufWriter::new(output));
    append_data(
        &mut archive,
        MANIFEST_PATH,
        manifest_bytes.len() as u64,
        manifest_bytes.as_slice(),
    )?;
    append_data(
        &mut archive,
        MARKDOWN_PATH,
        markdown.len() as u64,
        markdown.as_bytes(),
    )?;
    for (cid, attachment) in manifest
        .attachments
        .iter()
        .filter(|(_, item)| item.included)
    {
        let path = &blobs[cid].path;
        let file = File::open(path)
            .with_context(|| format!("could not open attachment {cid} at {}", path.display()))?;
        ensure!(
            file.metadata()?.len() == attachment.size,
            "incorrect size for attachment {cid}"
        );
        append_data(
            &mut archive,
            &attachment.filename(cid),
            attachment.size,
            file,
        )?;
    }
    let mut writer = archive.into_inner()?;
    writer.flush().context("could not flush pack")?;
    Ok(())
}

fn append_data(
    archive: &mut Builder<impl io::Write>,
    path: &str,
    size: u64,
    data: impl Read,
) -> Result<()> {
    let mut header = Header::new_ustar();
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(size);
    header.set_entry_type(tar::EntryType::Regular);
    archive
        .append_data(&mut header, path, data)
        .with_context(|| format!("could not write {path}"))?;
    Ok(())
}

fn read_pack(path: &Path) -> Result<VerifiedPack> {
    let file =
        File::open(path).with_context(|| format!("could not open pack {}", path.display()))?;
    read_archive(BufReader::new(file)).with_context(|| format!("invalid pack {}", path.display()))
}

fn read_archive(reader: impl BufRead) -> Result<VerifiedPack> {
    let mut archive = Archive::new(reader);
    let mut entries = archive.entries()?.raw(true);
    let mut bytes = Vec::new();
    expected_entry(&mut entries, MANIFEST_PATH)?.read_to_end(&mut bytes)?;
    let manifest: Manifest = serde_json::from_slice(&bytes).context("invalid manifest JSON")?;
    let manifest_sha256 = hex::encode(Sha256::digest(bytes));
    ensure!(
        manifest.version == PACK_VERSION,
        "unsupported pack version {}",
        manifest.version
    );
    check_references(&manifest)?;
    verify_markdown(
        expected_entry(&mut entries, MARKDOWN_PATH)?,
        &manifest.posts,
    )?;
    for (cid, attachment) in manifest
        .attachments
        .iter()
        .filter(|(_, item)| item.included)
    {
        let mut entry = expected_entry(&mut entries, &attachment.filename(cid))?;
        let (size, hash) = hash_reader(&mut entry)?;
        ensure!(
            size == attachment.size,
            "incorrect size for attachment {cid}"
        );
        ensure!(
            cid_from_sha256(&hash) == *cid,
            "CID mismatch for attachment {cid}"
        );
    }
    ensure!(
        entries.next().transpose()?.is_none(),
        "unexpected pack entries"
    );

    // The tar iterator stops after the first zero block or at EOF.
    let mut reader = archive.into_inner();
    let mut final_block = [0u8; 512];
    reader
        .read_exact(&mut final_block)
        .context("missing end-of-archive marker")?;
    ensure!(
        final_block == [0; 512] && reader.fill_buf()?.is_empty(),
        "unexpected data after pack entries"
    );
    Ok(VerifiedPack {
        manifest,
        manifest_sha256,
    })
}

fn expected_entry<'a, R: Read>(
    entries: &mut impl Iterator<Item = io::Result<Entry<'a, R>>>,
    path: &str,
) -> Result<Entry<'a, R>> {
    let entry = entries
        .next()
        .transpose()?
        .with_context(|| format!("missing {path}"))?;
    ensure!(
        entry.path_bytes() == path.as_bytes() && entry.header().entry_type().is_file(),
        "expected regular archive entry {path}"
    );
    Ok(entry)
}

fn check_references(manifest: &Manifest) -> Result<()> {
    let cited = manifest
        .posts
        .values()
        .flat_map(|post| post.attachments.iter())
        .collect::<BTreeSet<_>>();
    ensure!(
        cited.into_iter().eq(manifest.attachments.keys()),
        "post and attachment lists disagree"
    );
    for (cid, attachment) in &manifest.attachments {
        ensure!(is_raw_cid(cid), "invalid attachment CID {cid:?}");
        ensure!(
            attachment.included || manifest.base_manifest_sha256.is_some(),
            "full pack is missing attachment {cid}"
        );
    }
    Ok(())
}

fn verify_markdown(mut entry: impl Read, posts: &BTreeMap<String, PackedPost>) -> Result<()> {
    let mut heading = [0; DOCUMENT_HEADING.len()];
    entry.read_exact(&mut heading)?;
    ensure!(
        heading == DOCUMENT_HEADING.as_bytes(),
        "incorrect Markdown heading"
    );
    for (uri, post) in posts {
        let (size, hash) = hash_reader(&mut (&mut entry).take(post.size))?;
        ensure!(
            size == post.size && hex::encode(hash) == post.sha256,
            "Markdown digest mismatch for {uri}"
        );
    }
    ensure!(
        entry.read(&mut [0])? == 0,
        "unexpected content after last Markdown post"
    );
    Ok(())
}

fn hash_reader(reader: &mut impl Read) -> Result<(u64, [u8; 32])> {
    let mut hasher = Sha256::new();
    let size = io::copy(reader, &mut hasher)?;
    Ok((size, hasher.finalize().into()))
}

fn check_base(pack: &VerifiedPack, base: Option<&VerifiedPack>) -> Result<()> {
    let Some(digest) = &pack.manifest.base_manifest_sha256 else {
        ensure!(base.is_none(), "a full pack has no base");
        return Ok(());
    };
    let Some(base) = base else {
        bail!("incremental pack requires base manifest {digest}");
    };
    ensure!(
        base.manifest_sha256 == *digest,
        "base manifest digest mismatch"
    );
    for (cid, attachment) in &pack.manifest.attachments {
        if let Some(previous) = base.manifest.attachments.get(cid) {
            ensure!(
                !attachment.included
                    && attachment.size == previous.size
                    && attachment.mime_type == previous.mime_type,
                "incorrect inherited attachment {cid}"
            );
        } else {
            ensure!(
                attachment.included,
                "attachment {cid} is missing from the increment and base"
            );
        }
    }
    Ok(())
}
