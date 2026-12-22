//! What the publishers of models and container images say theirs are: sums to check copies against.

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use crate::{
    cmd,
    sys::{Cmd, Host},
};

/// Smaller files are quicker to download than to ask for.
const LEAST: u64 = 50_000_000;

/// A big file, by its SHA-256.
#[derive(Clone, Debug, PartialEq)]
pub struct Blob {
    pub sum: String,
    pub size: u64,
}

impl Blob {
    fn new(sum: &str, size: u64) -> Option<Self> {
        let sum = sum.trim_start_matches("sha256:");
        (is_sum(sum) && size >= LEAST).then(|| Self {
            sum: sum.into(),
            size,
        })
    }
}

pub fn is_sum(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The sums an image may go by; which one depends on Docker's image store.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageIds {
    /// What its tag stands for now.
    pub digest: String,
    /// The linux/amd64 manifest in that.
    pub manifest: String,
    pub config: String,
}

impl ImageIds {
    pub fn any(&self, id: &str) -> bool {
        [&self.digest, &self.manifest, &self.config]
            .into_iter()
            .any(|i| i == id)
    }
}

/// An image's name, read as Docker reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageName {
    pub registry: String,
    pub repository: String,
    /// A tag or a digest.
    pub version: String,
}

impl ImageName {
    pub fn parse(image: &str) -> Option<Self> {
        let host = |h: &str| h.contains(['.', ':']) || h == "localhost";
        let (registry, rest) = image
            .split_once('/')
            .filter(|(h, _)| host(h))
            .unwrap_or(("docker.io", image));
        let (rest, digest) = rest
            .split_once('@')
            .map_or((rest, None), |(r, d)| (r, Some(d)));
        let (rest, tag) = match rest.rsplit_once(':') {
            Some((r, t)) if !t.contains('/') => (r, t),
            _ => (rest, "latest"),
        };
        let repository = if registry == "docker.io" && !rest.contains('/') {
            format!("library/{rest}")
        } else {
            rest.to_owned()
        };
        let plain = |text: &str, more: &str| {
            text.starts_with(|c: char| c.is_ascii_alphanumeric())
                && text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || more.contains(c))
        };
        let version = digest.unwrap_or(tag);
        let proper = plain(rest, "._/-")
            && plain(registry, ".:-")
            && plain(&repository, "._/-")
            && !repository.contains("..")
            && plain(version.trim_start_matches('_'), "._:-");
        proper.then(|| Self {
            registry: registry.into(),
            repository,
            version: version.into(),
        })
    }
}

fn curl(seconds: &str) -> Cmd {
    cmd!["curl", "-sS", "--max-time", seconds].limit(60)
}

impl Host {
    pub fn sha256(&self, cmd: Cmd) -> Option<String> {
        let said = self.read(&cmd.limit(4 * 3600)).ok()?;
        said.split_whitespace()
            .next()
            .filter(|s| is_sum(s))
            .map(str::to_owned)
    }

    /// The big files of an Ollama model, from its registry.
    pub fn ollama_blobs(&self, model: &str) -> Vec<Blob> {
        let (name, tag) = match model.rsplit_once(':') {
            Some((name, tag)) if !tag.contains('/') => (name, tag),
            _ => (model, "latest"),
        };
        let (host, name) = match name.split('/').count() {
            1 => ("registry.ollama.ai", format!("library/{name}")),
            2 => ("registry.ollama.ai", name.to_owned()),
            _ => name
                .split_once('/')
                .map(|(h, n)| (h, n.to_owned()))
                .unwrap_or_default(),
        };
        let accept = "Accept: application/vnd.docker.distribution.manifest.v2+json";
        let get = curl("30").args([
            "-fL",
            "-H",
            accept,
            &format!("https://{host}/v2/{name}/manifests/{tag}"),
        ]);
        let manifest: Value = self
            .read(&get)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let layers = manifest["layers"].as_array().cloned().unwrap_or_default();
        layers
            .iter()
            .filter_map(|l| Blob::new(l["digest"].as_str()?, l["size"].as_u64()?))
            .collect()
    }

    /// The same of a file on Hugging Face, which says so in a header. Nothing for other sites.
    pub fn url_blob(&self, url: &str) -> Option<Blob> {
        let headers = self.run(&curl("30").args(["-I", url])).text();
        let header = |name: &str| {
            let of = |l: &str| {
                l.split_once(':')
                    .filter(|(n, _)| n.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.trim().trim_matches('"').to_owned())
            };
            headers.lines().rev().find_map(of)
        };
        Blob::new(
            &header("x-linked-etag")?,
            header("x-linked-size")?.parse().ok()?,
        )
    }

    /// A manifest, with its own sum, as anyone may read it. (Docker Hub and ghcr.io want a token even for that.)
    fn manifest(&self, image: &ImageName, version: &str) -> Result<(String, Value)> {
        let host = if image.registry == "docker.io" {
            "registry-1.docker.io"
        } else {
            &image.registry
        };
        let url = format!("https://{host}/v2/{}/manifests/{version}", image.repository);
        let accept = "Accept: application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, \
            application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";
        let asked = self
            .run(&curl("30").args(["-I", "-H", accept, &url]))
            .text();
        let mut get = curl("30").args(["-f", "-H", accept]);
        let wants = asked
            .lines()
            .find(|l| l.to_lowercase().starts_with("www-authenticate: bearer"));
        if let Some(wants) = wants {
            let field = |name: &str| {
                wants
                    .split_once(&format!("{name}=\""))
                    .and_then(|(_, rest)| rest.split_once('"'))
                    .map_or("", |(v, _)| v)
            };
            let realm = field("realm");
            ensure!(
                realm.starts_with("https://"),
                "the registry asks for a token elsewhere"
            );
            let (service, scope) = (
                format!("service={}", field("service")),
                format!("scope=repository:{}:pull", image.repository),
            );
            let said = self.read(&curl("30").args([
                "-f",
                "-G",
                realm,
                "--data-urlencode",
                &service,
                "--data-urlencode",
                &scope,
            ]))?;
            let said: Value = serde_json::from_str(&said)?;
            let token = said["token"]
                .as_str()
                .or(said["access_token"].as_str())
                .context("the registry gave no token")?;
            get = get
                .args(["-H", "@-"])
                .input(format!("Authorization: Bearer {token}\n"));
        }
        let done = self.run(&get.args([&url]));
        ensure!(
            done.ok(),
            "the registry does not answer: {}",
            done.complaint()
        );
        let sum = self
            .sha256(cmd!["sha256sum"].input(done.stdout.clone()))
            .context("sha256sum")?;
        Ok((sum, serde_json::from_slice(&done.stdout)?))
    }

    /// An image as its publisher has it now.
    pub fn image_ids(&self, image: &str) -> Result<ImageIds> {
        let name = ImageName::parse(image).context("that is no image name")?;
        let (digest, mut content) = self.manifest(&name, &name.version)?;
        ensure!(
            !name.version.starts_with("sha256:") || name.version == format!("sha256:{digest}"),
            "the registry gave another image"
        );
        let mut manifest = digest.clone();
        if let Some(all) = content["manifests"].as_array() {
            let ours = all.iter().find(|m| {
                m["platform"]["os"] == "linux" && m["platform"]["architecture"] == "amd64"
            });
            let wanted = ours
                .and_then(|m| m["digest"].as_str())
                .context("the image has no linux/amd64 part")?
                .to_owned();
            (manifest, content) = self.manifest(&name, &wanted)?;
            ensure!(
                wanted == format!("sha256:{manifest}"),
                "the registry gave another image"
            );
        }
        let config = content["config"]["digest"]
            .as_str()
            .and_then(|d| d.strip_prefix("sha256:"))
            .filter(|d| is_sum(d));
        Ok(ImageIds {
            digest,
            manifest,
            config: config.context("the image has no config")?.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{Pretend, done, failed};

    #[test]
    fn image_names_are_read_as_docker_does() {
        let read = |image: &str| {
            ImageName::parse(image)
                .map(|n| format!("{} {} {}", n.registry, n.repository, n.version))
        };
        for (image, parts) in [
            ("ollama/ollama", "docker.io ollama/ollama latest"),
            ("ubuntu:24.04", "docker.io library/ubuntu 24.04"),
            ("ghcr.io/a/b/c:v1", "ghcr.io a/b/c v1"),
            ("localhost:5000/x", "localhost:5000 x latest"),
            ("ghcr.io/a/b:v1@sha256:abc", "ghcr.io a/b sha256:abc"),
        ] {
            assert_eq!(read(image).as_deref(), Some(parts));
        }
        assert!(
            ["ghcr.io/../x", "a b", "", "-x"]
                .iter()
                .all(|i| read(i).is_none())
        );
    }

    #[test]
    fn a_models_files_come_from_its_own_registry() {
        let host = Pretend::new(&[]);
        let sum = "a".repeat(64);
        let layers = format!(
            "{{\"layers\":[{{\"digest\":\"sha256:{sum}\",\"size\":60000000}},{{\"digest\":\"sha256:{sum}\",\"size\":10}},{{\"digest\":\"sha256:../x\",\"size\":60000000}}]}}"
        );
        host.on("curl", move |_, _, _| done(layers.clone()));
        for (model, url) in [
            ("m", "registry.ollama.ai/v2/library/m/manifests/latest"),
            ("u/m:7b", "registry.ollama.ai/v2/u/m/manifests/7b"),
            ("hf.co/u/M-GGUF:Q4", "hf.co/v2/u/M-GGUF/manifests/Q4"),
        ] {
            assert_eq!(
                host.ollama_blobs(model),
                [Blob {
                    sum: "a".repeat(64),
                    size: 60_000_000
                }]
            );
            assert_eq!(host.ran(url), 1, "{url}");
        }
    }

    #[test]
    fn hugging_face_tells_a_files_sum() {
        let host = Pretend::new(&[]);
        let sum = "b".repeat(64);
        let headers =
            format!("HTTP/2 302\r\nX-Linked-Size: 70000000\r\nX-Linked-ETag: \"{sum}\"\r\n");
        host.on("curl", move |_, _, _| done(headers.clone()));
        assert_eq!(
            host.url_blob("https://huggingface.co/x")
                .expect("a blob")
                .size,
            70_000_000
        );
        host.on("curl", |_, _, _| {
            done("HTTP/2 200\r\ncontent-length: 70000000\r\n")
        });
        assert!(host.url_blob("https://example.com/x").is_none());
    }

    #[test]
    fn an_image_is_looked_up_with_a_token_and_checked() {
        let host = Pretend::new(&[]);
        let (index, amd, config) = ("1".repeat(64), "2".repeat(64), "3".repeat(64));
        let (i, a, c) = (index.clone(), amd.clone(), config.clone());
        host.on("sha256sum", move |_, _, input| {
            done(if input.starts_with(b"{\"manifests") {
                format!("{i} -")
            } else {
                format!("{a} -")
            })
        });
        let a = amd.clone();
        host.on("curl", move |_, cmd, input| match cmd.line() {
            line if line.contains("-I") => done("HTTP/2 401\nwww-authenticate: Bearer realm=\"https://auth.example/token\",service=\"reg\"\n"),
            line if line.contains("auth.example") => done("{\"token\":\"T\"}"),
            _ if input != b"Authorization: Bearer T\n" => failed(22, "401"),
            line if line.ends_with("/manifests/latest") => {
                done(format!("{{\"manifests\":[{{\"platform\":{{\"os\":\"linux\",\"architecture\":\"arm64\"}},\"digest\":\"x\"}},{{\"platform\":{{\"os\":\"linux\",\"architecture\":\"amd64\"}},\"digest\":\"sha256:{a}\"}}]}}"))
            }
            _ => done(format!("{{\"config\":{{\"digest\":\"sha256:{c}\"}}}}")),
        });
        let ids = host.image_ids("ghcr.io/a/b").expect("found");
        assert_eq!(
            ids,
            ImageIds {
                digest: index,
                manifest: amd,
                config
            }
        );
        assert!(ids.any(&"3".repeat(64)) && !ids.any(""));
        assert!(
            host.image_ids(&format!("ghcr.io/a/b@sha256:{}", "9".repeat(64)))
                .is_err()
        );
    }
}
