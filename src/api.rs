//! Jenkins HTTP API additions beyond the official CLI: typed job setup and artifacts.

use std::{
    collections::HashSet,
    io::Cursor,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use reqwest::{
    Client, Response, StatusCode,
    header::{HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;
use xmltree::{Element, XMLNode};

use crate::{
    cli::{ArtifactCommand, BuildCommand, Command, FolderCommand, PipelineCommand},
    failure,
};

const FOLDER_CLASS: &str = "com.cloudbees.hudson.plugins.folder.Folder";
const PIPELINE_CLASS: &str = "org.jenkinsci.plugins.workflow.cps.CpsFlowDefinition";

pub struct Api<'a> {
    client: &'a Client,
    base: &'a Url,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Artifact {
    file_name: String,
    relative_path: String,
}

#[derive(Serialize)]
struct Downloaded {
    relative_path: String,
    path: PathBuf,
    bytes: u64,
    sha256: String,
}

impl<'a> Api<'a> {
    pub fn new(client: &'a Client, base: &'a Url) -> Self {
        Self { client, base }
    }

    pub async fn execute(&self, command: &Command) -> Result<i32> {
        match command {
            Command::Folder {
                command: FolderCommand::Create { name, parents },
            } => {
                self.folder(name, *parents).await?;
                println!("{name}");
            }
            Command::Pipeline { command } => match command {
                PipelineCommand::Create {
                    name,
                    file,
                    description,
                    no_sandbox,
                } => {
                    let script = script(file).await?;
                    let xml = pipeline_xml(&script, description, !no_sandbox)?;
                    self.create_item(name, xml).await
                        .context("cannot create Pipeline; workflow-job and workflow-cps plugins must be installed")?;
                    println!("{name}");
                }
                PipelineCommand::Update {
                    name,
                    file,
                    no_sandbox,
                } => {
                    let script = script(file).await?;
                    let endpoint = append(job_url(self.base, name)?, &["config.xml"])?;
                    let previous = self.get(endpoint.clone()).await?.bytes().await?;
                    let xml = update_pipeline(&previous, &script, !no_sandbox)?;
                    self.post(endpoint, xml).await?;
                    println!("{name}");
                }
                _ => bail!("not an HTTP API command"),
            },
            Command::Build {
                command: BuildCommand::Status { job, build, json },
            } => {
                let (value, _) = self.build(job, build).await?;
                if *json {
                    println!("{}", serde_json::to_string_pretty(&value)?);
                } else {
                    println!(
                        "{} #{}: {}",
                        job,
                        value["number"],
                        if value["building"] == true {
                            "RUNNING"
                        } else {
                            value["result"].as_str().unwrap_or("UNKNOWN")
                        }
                    );
                }
            }
            Command::Artifact { command } => match command {
                ArtifactCommand::List { job, build, json } => {
                    let (value, _) = self.build(job, build).await?;
                    let artifacts: Vec<Artifact> =
                        serde_json::from_value(value["artifacts"].clone())
                            .context("server did not provide an artifact inventory")?;
                    if *json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "job": job, "build": value["number"], "artifacts": artifacts
                            }))?
                        );
                    } else {
                        for artifact in artifacts {
                            println!("{}", artifact.relative_path);
                        }
                    }
                }
                ArtifactCommand::Download {
                    job,
                    build,
                    path,
                    include,
                    output,
                    overwrite,
                    json,
                } => {
                    let (value, root) = self.build(job, build).await?;
                    let artifacts: Vec<Artifact> =
                        serde_json::from_value(value["artifacts"].clone())
                            .context("server did not provide an artifact inventory")?;
                    let artifacts = select_artifacts(artifacts, path, include)?;
                    // Validate the entire selected inventory before writing anything to disk.
                    for artifact in &artifacts {
                        safe_components(&artifact.relative_path)?;
                    }
                    std::fs::create_dir_all(output)?;
                    let output = std::fs::canonicalize(output)?;
                    let mut downloaded = Vec::new();
                    for artifact in artifacts {
                        let components = safe_components(&artifact.relative_path)?;
                        let mut endpoint = append(root.clone(), &["artifact"])?;
                        for component in &components {
                            endpoint = append(endpoint, &[component])?;
                        }
                        let destination = destination(&output, &components)?;
                        let result = self
                            .download(endpoint, &destination, *overwrite, artifact.relative_path)
                            .await?;
                        if !json {
                            println!(
                                "{} ({} bytes, sha256 {})",
                                result.path.display(),
                                result.bytes,
                                result.sha256
                            );
                        }
                        downloaded.push(result);
                    }
                    if *json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "job": job, "build": value["number"], "files": downloaded
                            }))?
                        );
                    }
                }
            },
            _ => bail!("not an HTTP API command"),
        }
        Ok(0)
    }

    async fn get(&self, mut endpoint: Url) -> Result<Response> {
        for _ in 0..6 {
            let response = self.client.get(endpoint.clone()).send().await?;
            if response.status().is_redirection() {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .context("redirect is missing Location")?
                    .to_str()?;
                let next = endpoint.join(location)?;
                ensure!(
                    next.origin() == self.base.origin()
                        && next.username().is_empty()
                        && next.password().is_none(),
                    "refusing cross-origin API/artifact redirect; credentials will not be forwarded"
                );
                endpoint = next;
                continue;
            }
            return check(response);
        }
        bail!("too many API redirects")
    }

    async fn post(&self, endpoint: Url, body: Vec<u8>) -> Result<()> {
        let mut request = self
            .client
            .post(endpoint)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/xml; charset=UTF-8",
            )
            .body(body);
        // API tokens are crumb-exempt, but username/password authentication is not.
        // A shared cookie jar binds the crumb to the same HTTP session.
        let crumb = self
            .client
            .get(self.base.join("crumbIssuer/api/json")?)
            .send()
            .await?;
        if crumb.status() != StatusCode::NOT_FOUND {
            let crumb: serde_json::Value = check(crumb)?.json().await?;
            let name = crumb["crumbRequestField"]
                .as_str()
                .context("invalid crumb issuer response")?;
            let value = crumb["crumb"]
                .as_str()
                .context("invalid crumb issuer response")?;
            ensure!(
                ![
                    "authorization",
                    "proxy-authorization",
                    "cookie",
                    "host",
                    "content-length",
                    "transfer-encoding",
                    "connection",
                    "content-type"
                ]
                .contains(&name.to_ascii_lowercase().as_str()),
                "unsafe crumb header name"
            );
            let name =
                HeaderName::from_bytes(name.as_bytes()).context("invalid crumb header name")?;
            let mut value = HeaderValue::from_str(value)
                .map_err(|_| anyhow::anyhow!("invalid crumb header value"))?;
            value.set_sensitive(true);
            request = request.header(name, value);
        }
        // Never retry POSTs, including on connection loss or CSRF/auth failures.
        check(request.send().await?)?;
        Ok(())
    }

    async fn create_item(&self, name: &str, xml: Vec<u8>) -> Result<()> {
        let segments = job_components(name)?;
        let (leaf, parents) = segments.split_last().context("empty job name")?;
        let parent = if parents.is_empty() {
            self.base.clone()
        } else {
            job_url(self.base, &parents.join("/"))?
        };
        let mut endpoint = append(parent, &["createItem"])?;
        endpoint.query_pairs_mut().append_pair("name", leaf);
        self.post(endpoint, xml).await
    }

    async fn folder(&self, name: &str, parents: bool) -> Result<()> {
        let segments = job_components(name)?;
        let count = segments.len();
        for index in 1..=count {
            if !parents && index != count {
                continue;
            }
            let current = segments[..index].join("/");
            let endpoint = append(job_url(self.base, &current)?, &["api", "json"])?;
            let response = self.client.get(endpoint).send().await?;
            if response.status().is_success() {
                let value: serde_json::Value = response.json().await?;
                ensure!(
                    value["_class"].as_str() == Some(FOLDER_CLASS),
                    "'{current}' exists but is not a Folder"
                );
                ensure!(
                    parents,
                    "folder '{current}' already exists; use --parents for idempotent creation"
                );
            } else if response.status() == StatusCode::NOT_FOUND {
                self.create_item(&current, folder_xml()?).await.context(
                    "cannot create folder; the cloudbees-folder plugin must be installed",
                )?;
            } else {
                check(response)?;
            }
        }
        Ok(())
    }

    async fn build(&self, job: &str, selector: &str) -> Result<(serde_json::Value, Url)> {
        ensure!(
            !selector.is_empty()
                && selector
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric()
                        || matches!(character, '-' | '_')),
            "build must be a number or permalink, not a path"
        );
        let job = job_url(self.base, job)?;
        let mut endpoint = append(job.clone(), &[selector, "api", "json"])?;
        endpoint.query_pairs_mut().append_pair("tree", "number,building,result,duration,estimatedDuration,timestamp,url,artifacts[fileName,relativePath]");
        let value: serde_json::Value = self.get(endpoint).await?.json().await?;
        let number = value["number"]
            .as_u64()
            .context("server did not resolve a concrete build number")?;
        // Pin aliases once so concurrent builds cannot change the inventory during download.
        Ok((value, append(job, &[&number.to_string()])?))
    }

    async fn download(
        &self,
        endpoint: Url,
        destination: &Path,
        overwrite: bool,
        relative_path: String,
    ) -> Result<Downloaded> {
        if let Ok(metadata) = std::fs::symlink_metadata(destination) {
            ensure!(
                !metadata.file_type().is_symlink() && metadata.is_file(),
                "destination is not a regular file"
            );
            ensure!(
                overwrite,
                "destination already exists: {}; use --overwrite",
                destination.display()
            );
        }
        let response = self.get(endpoint).await?;
        let parent = destination
            .parent()
            .context("artifact destination has no parent")?;
        let temporary = tempfile::NamedTempFile::new_in(parent)?;
        let mut file = tokio::fs::File::from_std(temporary.as_file().try_clone()?);
        let mut stream = response.bytes_stream();
        let mut hash = Sha256::new();
        let mut bytes = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            file.write_all(&chunk).await?;
            hash.update(&chunk);
            bytes = bytes
                .checked_add(chunk.len() as u64)
                .context("artifact size overflow")?;
        }
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
        if overwrite {
            temporary
                .persist(destination)
                .map_err(|error| error.error)?;
        } else {
            temporary
                .persist_noclobber(destination)
                .map_err(|error| error.error)?;
        }
        Ok(Downloaded {
            relative_path,
            path: destination.to_owned(),
            bytes,
            sha256: format!("{:x}", hash.finalize()),
        })
    }
}

fn check(response: Response) -> Result<Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let code = match response.status().as_u16() {
        401 => 7,
        403 => 6,
        404 | 409 => 3,
        _ => 1,
    };
    Err(failure::error(
        code,
        format!(
            "Jenkins API returned HTTP {} for {}",
            response.status(),
            response.url().path()
        ),
    ))
}

fn append(mut url: Url, segments: &[&str]) -> Result<Url> {
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("URL cannot be used as a base"))?
        .pop_if_empty()
        .extend(segments.iter().copied());
    Ok(url)
}

fn job_components(name: &str) -> Result<Vec<&str>> {
    let parts: Vec<_> = name.split('/').collect();
    ensure!(
        parts.iter().all(|part| !part.is_empty()
            && *part != "."
            && *part != ".."
            && !part.contains('\\')
            && !part.chars().any(char::is_control)),
        "invalid job/folder path"
    );
    Ok(parts)
}

fn job_url(base: &Url, name: &str) -> Result<Url> {
    let mut endpoint = base.clone();
    for segment in job_components(name)? {
        endpoint = append(endpoint, &["job", segment])?;
    }
    Ok(endpoint)
}

async fn script(path: &Path) -> Result<String> {
    if path == Path::new("-") {
        let mut script = String::new();
        tokio::io::stdin().read_to_string(&mut script).await?;
        Ok(script)
    } else {
        tokio::fs::read_to_string(path)
            .await
            .context("cannot read UTF-8 Jenkinsfile")
    }
}

fn text_element(name: &str, text: &str) -> Element {
    let mut element = Element::new(name);
    element.children.push(XMLNode::Text(text.to_owned()));
    element
}

fn definition(script: &str, sandbox: bool) -> Element {
    let mut element = Element::new("definition");
    element
        .attributes
        .insert("class".into(), PIPELINE_CLASS.into());
    element.children.extend([
        XMLNode::Element(text_element("script", script)),
        XMLNode::Element(text_element(
            "sandbox",
            if sandbox { "true" } else { "false" },
        )),
    ]);
    element
}

fn xml(element: &Element) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    element.write_with_config(
        &mut output,
        xmltree::EmitterConfig::new().write_document_declaration(false),
    )?;
    Ok(output)
}

fn pipeline_xml(script: &str, description: &str, sandbox: bool) -> Result<Vec<u8>> {
    let mut root = Element::new("flow-definition");
    root.children.extend([
        XMLNode::Element(text_element("description", description)),
        XMLNode::Element(Element::new("properties")),
        XMLNode::Element(definition(script, sandbox)),
        XMLNode::Element(text_element("disabled", "false")),
    ]);
    xml(&root)
}

fn update_pipeline(previous: &[u8], script: &str, sandbox: bool) -> Result<Vec<u8>> {
    let mut root = Element::parse_with_config(
        Cursor::new(previous),
        xmltree::ParserConfig::new()
            .trim_whitespace(false)
            .whitespace_to_characters(true)
            .ignore_comments(false),
    )
    .context("cannot parse Pipeline config.xml")?;
    ensure!(
        root.name == "flow-definition",
        "target is not an inline Pipeline job"
    );
    if let Some(existing) = root.get_child("definition") {
        ensure!(
            existing
                .attributes
                .get("class")
                .is_none_or(|class| class == PIPELINE_CLASS),
            "refusing to replace a non-inline/SCM Pipeline definition; use job update with explicit XML"
        );
    }
    root.children
        .retain(|node| !matches!(node, XMLNode::Element(element) if element.name == "definition"));
    root.children
        .push(XMLNode::Element(definition(script, sandbox)));
    xml(&root)
}

fn folder_xml() -> Result<Vec<u8>> {
    let mut root = Element::new(FOLDER_CLASS);
    root.children
        .push(XMLNode::Element(Element::new("properties")));
    xml(&root)
}

fn select_artifacts(
    artifacts: Vec<Artifact>,
    paths: &[String],
    patterns: &[String],
) -> Result<Vec<Artifact>> {
    for path in paths {
        safe_components(path)?;
    }
    let mut builder = globset::GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(globset::Glob::new(pattern).context("invalid artifact glob")?);
    }
    let globs = builder.build()?;
    let mut seen = HashSet::new();
    let mut portable_seen = HashSet::new();
    let mut selected = Vec::new();
    for artifact in artifacts {
        if (!paths.is_empty() && !paths.contains(&artifact.relative_path))
            || (!patterns.is_empty() && !globs.is_match(&artifact.relative_path))
        {
            continue;
        }
        ensure!(
            seen.insert(artifact.relative_path.clone()),
            "duplicate artifact path in server inventory"
        );
        ensure!(
            portable_seen.insert(artifact.relative_path.to_lowercase()),
            "artifact inventory contains case-colliding paths"
        );
        selected.push(artifact);
    }
    ensure!(
        !selected.is_empty(),
        "no artifacts matched the requested selection"
    );
    ensure!(
        paths.iter().all(|path| seen.contains(path)),
        "one or more requested artifacts do not exist"
    );
    Ok(selected)
}

fn safe_components(value: &str) -> Result<Vec<&str>> {
    let parts: Vec<_> = value.split('/').collect();
    ensure!(
        !value.is_empty()
            && !value.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
            && !value.chars().any(char::is_control)
            && parts.iter().all(|part| !part.is_empty()
                && *part != "."
                && *part != ".."
                && !part.ends_with(['.', ' '])
                && !reserved_name(part)),
        "unsafe artifact relative path"
    );
    Ok(parts)
}

fn reserved_name(value: &str) -> bool {
    let base = value
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        base.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

fn destination(root: &Path, components: &[&str]) -> Result<PathBuf> {
    let mut current = root.to_owned();
    let (file, parents) = components.split_last().context("empty artifact path")?;
    for component in parents {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "artifact parent is not a real directory"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current)?
            }
            Err(error) => return Err(error.into()),
        }
        ensure!(
            std::fs::canonicalize(&current)?.starts_with(root),
            "artifact parent escapes output directory"
        );
    }
    current.push(file);
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_job_urls_preserve_context_and_encode_segments() {
        assert_eq!(
            job_url(
                &Url::parse("https://ci.example/jenkins/").unwrap(),
                "team space/项目"
            )
            .unwrap()
            .as_str(),
            "https://ci.example/jenkins/job/team%20space/job/%E9%A1%B9%E7%9B%AE"
        );
    }

    #[test]
    fn artifact_paths_reject_traversal_and_windows_escape_forms() {
        for path in [
            "../secret",
            "/etc/passwd",
            "a/../../b",
            "a\\b",
            "C:/file",
            "a//b",
            "NUL.txt",
            "a/x.",
            "a/x:stream",
        ] {
            assert!(safe_components(path).is_err(), "{path}");
        }
        assert!(safe_components("dist/报告 & data.bin").is_ok());
    }

    #[test]
    fn pipeline_xml_roundtrips_special_characters_without_injection() {
        let script = "node { echo '<&雪>'; }";
        let data = pipeline_xml(script, "<description>", true).unwrap();
        let element = Element::parse(data.as_slice()).unwrap();
        assert_eq!(
            element
                .get_child("definition")
                .unwrap()
                .get_child("script")
                .unwrap()
                .get_text()
                .unwrap(),
            script
        );
    }

    #[test]
    fn pipeline_update_preserves_unrelated_configuration() {
        let data = b"<flow-definition><description>keep</description><properties><custom>keep</custom><blank>  </blank></properties><disabled>true</disabled><definition class=\"org.jenkinsci.plugins.workflow.cps.CpsFlowDefinition\"><script>old</script></definition></flow-definition>";
        let updated = update_pipeline(data, "echo 'new'", true).unwrap();
        let element = Element::parse(updated.as_slice()).unwrap();
        assert!(String::from_utf8_lossy(&updated).contains("<blank>  </blank>"));
        assert_eq!(
            element
                .get_child("description")
                .unwrap()
                .get_text()
                .unwrap(),
            "keep"
        );
        assert_eq!(
            element.get_child("disabled").unwrap().get_text().unwrap(),
            "true"
        );
        assert!(
            element
                .get_child("properties")
                .unwrap()
                .get_child("custom")
                .is_some()
        );
        assert_eq!(
            element
                .children
                .iter()
                .filter(|node| matches!(node, XMLNode::Element(e) if e.name == "definition"))
                .count(),
            1
        );
    }

    #[test]
    fn inline_updates_refuse_to_silently_destroy_scm_configuration() {
        let data = br#"<flow-definition><definition class="org.jenkinsci.plugins.workflow.cps.CpsScmFlowDefinition"><scm>keep</scm></definition></flow-definition>"#;
        assert!(update_pipeline(data, "echo 'new'", true).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn preexisting_directory_symlinks_are_not_followed() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        assert!(destination(root.path(), &["escape", "secret"]).is_err());
    }
}
