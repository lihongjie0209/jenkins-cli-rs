use std::{
    process::Output,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

#[derive(Clone, Copy)]
enum Mode {
    Artifacts,
    Traversal,
    Redirect,
    Truncated,
    Mutation,
    FailedMutation,
}

type RecordedRequest = (String, String, Vec<u8>);

struct Server {
    url: String,
    seen: Arc<Mutex<Vec<RecordedRequest>>>,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn start(mode: Mode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/jenkins/", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let requests = seen.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let requests = requests.clone();
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    while !bytes.ends_with(b"\r\n\r\n") {
                        let Ok(byte) = socket.read_u8().await else {
                            return;
                        };
                        bytes.push(byte);
                    }
                    let header = String::from_utf8(bytes).unwrap();
                    let line = header.lines().next().unwrap().to_owned();
                    let length = header
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    let mut body = vec![0; length];
                    if socket.read_exact(&mut body).await.is_err() {
                        return;
                    }
                    requests.lock().unwrap().push((line.clone(), header, body));
                    let path = line
                        .split_whitespace()
                        .nth(1)
                        .unwrap()
                        .split('?')
                        .next()
                        .unwrap();
                    let (status, extra, body, announced) = if path
                        .ends_with("/crumbIssuer/api/json")
                    {
                        (
                            "200 OK",
                            "Content-Type: application/json\r\nSet-Cookie: JSESSIONID=test-session; Path=/jenkins/\r\n",
                            br#"{"crumbRequestField":"Jenkins-Crumb","crumb":"test-crumb"}"#
                                .to_vec(),
                            None,
                        )
                    } else if path.ends_with("/lastSuccessfulBuild/api/json") {
                        let relative = if matches!(mode, Mode::Traversal) {
                            "../outside.txt"
                        } else {
                            "dist/data.bin"
                        };
                        ("200 OK", "Content-Type: application/json\r\n",
                            format!(r#"{{"number":7,"building":false,"result":"SUCCESS","artifacts":[{{"fileName":"data.bin","relativePath":"{relative}"}}]}}"#).into_bytes(), None)
                    } else if path.ends_with("/7/artifact/dist/data.bin") {
                        if matches!(mode, Mode::Redirect) {
                            (
                                "302 Found",
                                "Location: http://localhost:9/credentials-must-not-leak\r\n",
                                Vec::new(),
                                None,
                            )
                        } else {
                            (
                                "200 OK",
                                "",
                                b"\0\xffartifact\n".to_vec(),
                                if matches!(mode, Mode::Truncated) {
                                    Some(9999)
                                } else {
                                    None
                                },
                            )
                        }
                    } else if line.starts_with("POST ") {
                        (
                            if matches!(mode, Mode::FailedMutation) {
                                "500 Internal Server Error"
                            } else {
                                "200 OK"
                            },
                            "",
                            Vec::new(),
                            None,
                        )
                    } else {
                        ("404 Not Found", "", Vec::new(), None)
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                        announced.unwrap_or(body.len())
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        Self { url, seen, task }
    }

    async fn cli(&self, args: &[&str]) -> Output {
        let directory = tempfile::tempdir().unwrap();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_jenkins"));
        for (name, _) in std::env::vars()
            .filter(|(name, _)| name.starts_with("JENKINS_") || name.starts_with("HUDSON_"))
        {
            command.env_remove(name);
        }
        command
            .arg("--config")
            .arg(directory.path().join("config.toml"))
            .arg("--url")
            .arg(&self.url)
            .args([
                "--no-proxy",
                "--transport",
                "websocket",
                "--auth",
                "user:token",
            ])
            .args(args);
        tokio::time::timeout(Duration::from_secs(10), command.output())
            .await
            .unwrap()
            .unwrap()
    }
}

#[tokio::test]
async fn artifact_download_pins_build_and_preserves_binary_bytes_and_hash() {
    let server = Server::start(Mode::Artifacts).await;
    let directory = tempfile::tempdir().unwrap();
    let output = server
        .cli(&[
            "artifact",
            "download",
            "team/job",
            "--output",
            directory.path().to_str().unwrap(),
            "--json",
        ])
        .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(directory.path().join("dist/data.bin")).unwrap(),
        b"\0\xffartifact\n"
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["build"], 7);
    assert_eq!(value["files"][0]["bytes"], 11);
    assert_eq!(value["files"][0]["sha256"].as_str().unwrap().len(), 64);
    assert!(
        server
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|(line, _, _)| line.contains("/job/team/job/job/7/artifact/"))
    );
}

#[tokio::test]
async fn artifact_download_rejects_traversal_before_creating_output() {
    let server = Server::start(Mode::Traversal).await;
    let directory = tempfile::tempdir().unwrap();
    let output_dir = directory.path().join("not-created");
    let output = server
        .cli(&[
            "artifact",
            "download",
            "job",
            "--output",
            output_dir.to_str().unwrap(),
        ])
        .await;
    assert!(!output.status.success());
    assert!(!output_dir.exists());
    assert!(!directory.path().join("outside.txt").exists());
}

#[tokio::test]
async fn interrupted_download_never_publishes_a_partial_final_file() {
    let server = Server::start(Mode::Truncated).await;
    let directory = tempfile::tempdir().unwrap();
    let output = server
        .cli(&[
            "artifact",
            "download",
            "job",
            "--output",
            directory.path().to_str().unwrap(),
        ])
        .await;
    assert!(!output.status.success());
    assert!(!directory.path().join("dist/data.bin").exists());
    assert_eq!(
        std::fs::read_dir(directory.path().join("dist"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn artifact_download_never_forwards_credentials_to_cross_origin_redirects() {
    let server = Server::start(Mode::Redirect).await;
    let directory = tempfile::tempdir().unwrap();
    let output = server
        .cli(&[
            "artifact",
            "download",
            "job",
            "--output",
            directory.path().to_str().unwrap(),
        ])
        .await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cross-origin"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("token"));
}

#[tokio::test]
async fn artifact_download_does_not_overwrite_existing_files_by_default() {
    let server = Server::start(Mode::Artifacts).await;
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("dist")).unwrap();
    std::fs::write(directory.path().join("dist/data.bin"), b"original").unwrap();
    let output = server
        .cli(&[
            "artifact",
            "download",
            "job",
            "--output",
            directory.path().to_str().unwrap(),
        ])
        .await;
    assert!(!output.status.success());
    assert_eq!(
        std::fs::read(directory.path().join("dist/data.bin")).unwrap(),
        b"original"
    );
}

#[tokio::test]
async fn pipeline_create_uses_session_bound_crumb_and_escaped_xml() {
    let server = Server::start(Mode::Mutation).await;
    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("Jenkinsfile");
    std::fs::write(&script, "node { echo '<&雪>' }").unwrap();
    let output = server
        .cli(&[
            "pipeline",
            "create",
            "team/job",
            "--file",
            script.to_str().unwrap(),
        ])
        .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.seen.lock().unwrap();
    let (line, headers, body) = requests
        .iter()
        .find(|(line, _, _)| line.starts_with("POST "))
        .unwrap();
    assert!(line.contains("/job/team/createItem?name=job"));
    let lower = headers.to_ascii_lowercase();
    assert!(lower.contains("content-type: application/xml; charset=utf-8"));
    assert!(lower.contains("jenkins-crumb: test-crumb"));
    assert!(lower.contains("cookie: jsessionid=test-session"));
    let xml = xmltree::Element::parse(body.as_slice()).unwrap();
    assert_eq!(
        xml.get_child("definition")
            .unwrap()
            .get_child("script")
            .unwrap()
            .get_text()
            .unwrap(),
        "node { echo '<&雪>' }"
    );
}

#[tokio::test]
async fn failed_pipeline_mutations_are_not_retried() {
    let server = Server::start(Mode::FailedMutation).await;
    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("Jenkinsfile");
    std::fs::write(&script, "node {}").unwrap();
    let output = server
        .cli(&[
            "pipeline",
            "create",
            "job",
            "--file",
            script.to_str().unwrap(),
        ])
        .await;
    assert!(!output.status.success());
    assert_eq!(
        server
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(line, _, _)| line.starts_with("POST "))
            .count(),
        1
    );
}

#[tokio::test]
async fn nested_folder_creation_uses_one_create_per_missing_segment() {
    let server = Server::start(Mode::Mutation).await;
    let output = server
        .cli(&["folder", "create", "team/backend", "--parents"])
        .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.seen.lock().unwrap();
    let posts: Vec<_> = requests
        .iter()
        .filter(|(line, _, _)| line.starts_with("POST "))
        .collect();
    assert_eq!(posts.len(), 2);
    assert!(posts[0].0.contains("/jenkins/createItem?name=team"));
    assert!(
        posts[1]
            .0
            .contains("/jenkins/job/team/createItem?name=backend")
    );
    assert_eq!(
        xmltree::Element::parse(posts[0].2.as_slice()).unwrap().name,
        "com.cloudbees.hudson.plugins.folder.Folder"
    );
}

#[tokio::test]
async fn build_status_exposes_structured_result_without_mutating_the_server() {
    let server = Server::start(Mode::Artifacts).await;
    let output = server
        .cli(&["build", "status", "job", "lastSuccessfulBuild", "--json"])
        .await;
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["number"], 7);
    assert_eq!(value["result"], "SUCCESS");
    assert!(
        !server
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|(line, _, _)| line.starts_with("POST "))
    );
}
