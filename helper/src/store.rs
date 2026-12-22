//! Models and container images on the NAS, where the hosts keep their build caches too, so another machine
//! copies them over the LAN: models/blobs/sha256-<sum> and images/<registry>/<repository>/sha256-<digest>.tar.zst.
//! The host does the copying: the VM can't reach the NAS. Sums are the publisher's, asked for each time, and
//! every file is checked against them on the way there and on the way back. (`docker load` checks every layer
//! against the image's config, and the image it makes is kept only if its ID is the publisher's.)

use std::{fs, path::PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::{
    cmd,
    gpu::{PHASE, Workload},
    host::{private_dir, read_text, remove, write},
    nas::Way,
    publisher::{Blob, ImageIds, ImageName},
    sys::{Cmd, Host},
};

const UNIT: &str = "gh-console-store";
const STATE: &str = "store.state";
const LONG: u64 = 6 * 3600;

fn blob_path(blob: &Blob) -> String {
    format!("models/blobs/sha256-{}", blob.sum)
}
fn image_path(image: &str, ids: &ImageIds) -> Option<String> {
    let name = ImageName::parse(image)?;
    Some(format!(
        "images/{}/{}/sha256-{}.tar.zst",
        name.registry, name.repository, ids.digest
    ))
}

impl Host {
    /// Copies a file from the NAS to this machine, for as long as `then` needs it. False if any of it fails.
    fn restore(&self, path: &str, size: u64, then: impl FnOnce(&PathBuf) -> bool) -> bool {
        let dir = self.paths.stage.join("in");
        if !self.room_for(size) || private_dir(&dir).is_err() {
            return false;
        }
        let name = path.rsplit('/').next().unwrap_or_default();
        let (file, mark) = (dir.join(name), self.paths.run.join("restore"));
        let _ = write(&mark, format!("{size} {name}")); // for the status
        let done = self.nas_get(path, &file).unwrap_or(false) && then(&file);
        remove(&mark);
        remove(&file);
        if !done {
            println!("the copy on the NAS could not be used; downloading instead");
        }
        done
    }

    /// Whether the GPU VM has the file afterwards.
    pub fn blob_restore(&self, blob: &Blob, to: &str) -> bool {
        if self.ok(&self.gpu(["test", "-s", to])) {
            return true;
        }
        if !self.nas_can(Way::Read) || self.nas_bytes(&blob_path(blob)) != Some(blob.size) {
            return false;
        }
        self.note(PHASE, "copying the model from the NAS");
        self.restore(&blob_path(blob), blob.size, |file| {
            let (dir, part) = (
                to.rsplit_once('/').map_or("/", |(dir, _)| dir),
                format!("{to}.nas"),
            );
            self.sha256(cmd!["sha256sum"].input_file(file)).as_ref() == Some(&blob.sum)
                && self.ok(&self.gpu(["mkdir", "-p", dir]))
                && self.ok(&self
                    .gpu(["dd", "bs=1M", "status=none", &format!("of={part}")])
                    .input_file(file)
                    .limit(LONG))
                && self.ok(&self.gpu(["mv", &part, to]))
        })
    }

    /// Whether the GPU VM has the publisher's image afterwards.
    pub fn image_restore(&self, image: &str, ids: &ImageIds) -> bool {
        let Some(path) = image_path(image, ids).filter(|_| self.nas_can(Way::Read)) else {
            return false;
        };
        let Some(size) = self.nas_bytes(&path) else {
            return false;
        };
        self.note(PHASE, &format!("copying {image} from the NAS"));
        let done = self.restore(&path, size, |file| {
            let load = self
                .gpu(["docker", "load", "-q"])
                .fed_by(cmd!["zstd", "-dcq"].input_file(file).limit(LONG))
                .limit(LONG);
            self.ok(&load) && self.gpu_has_image(image, ids)
        });
        if !done {
            self.run(&self.gpu(["docker", "rmi", "-f", image]));
        }
        done
    }

    // --- Saving ---

    pub fn store_start(&self) -> Result<()> {
        if self.nas_can(Way::Write) {
            self.spawn(UNIT, &["store-apply"])
        } else {
            Ok(())
        }
    }
    pub fn store_stop(&self) {
        self.stop_unit(UNIT);
        self.forget_note(STATE);
        let _ = fs::remove_dir_all(self.paths.stage.join("out"));
    }
    pub fn store(&self) -> Result<String> {
        ensure!(self.workload().is_some(), "nothing runs on the GPU");
        ensure!(
            self.nas_can(Way::Write),
            "this machine may not write to the NAS"
        );
        self.store_stop();
        self.store_start()?;
        Ok("saving to the NAS".into())
    }

    /// In a unit of its own once the workload is up: what the NAS lacks goes there.
    pub fn store_apply(&self) -> Result<()> {
        self.note(STATE, "checking");
        let done = self
            .workload()
            .context("nothing runs on the GPU")
            .and_then(|w| self.store_all(&w));
        let _ = fs::remove_dir_all(self.paths.stage.join("out"));
        match &done {
            Ok(0) => self.forget_note(STATE),
            Ok(_) => self.note(STATE, "saved"),
            Err(e) => self.note(STATE, &format!("failed: {e:#}")),
        }
        done.map(drop)
    }
    /// How many are there now.
    fn store_all(&self, workload: &Workload) -> Result<usize> {
        let mut count = 0;
        // The image first: another machine would wait longest for it. Only the publisher's is saved.
        let image = &workload.image;
        if let Ok(ids) = self.image_ids(image)
            && self.gpu_has_image(image, &ids)
            && let Some(path) = image_path(image, &ids)
        {
            if self.nas_bytes(&path).is_none() {
                let size = self
                    .run(&self.gpu(["docker", "image", "inspect", "-f", "{{.Size}}", image]))
                    .text()
                    .parse()
                    .unwrap_or(0);
                self.store_one(&path, size, |file| {
                    // With containerd's image store, `docker save` wants every platform unless told one.
                    let driver = self
                        .run(&self.gpu(["docker", "info", "-f", "{{json .DriverStatus}}"]))
                        .text();
                    let platform: &[&str] = if driver.contains("io.containerd.snapshotter") {
                        &["--platform", "linux/amd64"]
                    } else {
                        &[]
                    };
                    let save = self
                        .gpu(["docker", "save"])
                        .args(platform.iter().copied())
                        .args([image.as_str()])
                        .limit(LONG);
                    let pack = cmd!["zstd", "-q", "-T0", "-3"]
                        .fed_by(save)
                        .output_file(file)
                        .limit(LONG);
                    let whole = cmd!["zstd", "-tq", file.display().to_string()].limit(LONG);
                    ensure!(
                        self.ok(&pack) && self.ok(&whole),
                        "could not export {image} from the GPU VM"
                    );
                    Ok(())
                })?;
            }
            count += 1;
        }
        let models = workload.blobs().into_iter().flat_map(|dir| {
            let blobs = workload
                .ollama_models
                .iter()
                .flat_map(|m| self.ollama_blobs(m));
            blobs
                .map(move |b| (format!("{dir}/sha256-{}", b.sum), b))
                .collect::<Vec<_>>()
        });
        let files = workload
            .files
            .iter()
            .filter_map(|f| Some((format!("/data/{}", f.path), self.url_blob(&f.url)?)));
        for (from, blob) in models.chain(files) {
            if self.nas_bytes(&blob_path(&blob)) != Some(blob.size) {
                if !self.ok(&self.gpu(["test", "-s", &from])) {
                    continue;
                }
                self.store_one(&blob_path(&blob), blob.size, |file| {
                    let copied = self.ok(&self.gpu(["cat", &from]).output_file(file).limit(LONG));
                    let same = copied
                        && self.sha256(cmd!["sha256sum"].input_file(file)).as_ref()
                            == Some(&blob.sum);
                    ensure!(
                        same,
                        "{} is not what its publisher has",
                        from.rsplit('/').next().unwrap_or_default()
                    );
                    Ok(())
                })?;
            }
            count += 1;
        }
        Ok(count)
    }
    fn store_one(
        &self,
        path: &str,
        size: u64,
        make: impl FnOnce(&PathBuf) -> Result<()>,
    ) -> Result<()> {
        ensure!(
            self.room_for(size),
            "not enough room on this machine to copy it"
        );
        let out = self.paths.stage.join("out");
        let _ = fs::remove_dir_all(&out);
        let file = out.join(path);
        private_dir(file.parent().context("a folder")?)?;
        self.note(STATE, "preparing");
        make(&file)?;
        let total = fs::metadata(&file)?.len();
        write(&self.paths.run.join("store.progress"), format!("0 {total}"))?;
        self.note(STATE, "saving");
        let places = [format!("{}/", out.display()), self.nas_at(Way::Write, "")];
        let send = self
            .rsync(Way::Write)
            .args([
                "-rt",
                "--omit-dir-times",
                "--no-h",
                "--outbuf=N",
                "--info=progress2",
            ])
            .args(places);
        self.store_send(&send, total)?;
        fs::remove_dir_all(out)?;
        Ok(())
    }
    /// rsync rewrites one line with how far it is; that goes to the status.
    fn store_send(&self, send: &Cmd, total: u64) -> Result<()> {
        let mut last = String::new();
        let code = self.sys.follow(send, &mut |line| {
            last = line
                .rsplit('\r')
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned();
            if let Some(done) = last
                .split(' ')
                .next()
                .and_then(|n| n.replace([',', 'B'], "").parse::<u64>().ok())
            {
                let _ = write(
                    &self.paths.run.join("store.progress"),
                    format!("{done} {total}"),
                );
            }
        })?;
        ensure!(
            code == Some(0),
            "{}",
            last.chars().take(200).collect::<String>()
        );
        Ok(())
    }
}

/// Null when there is nothing to tell.
pub fn status(host: &Host) -> Value {
    let Some(note) = host.noted(STATE) else {
        return Value::Null;
    };
    let over = note.text.starts_with("failed") || note.text == "saved";
    let state = if over || host.active(UNIT) {
        note.text
    } else {
        "failed: it was interrupted".into()
    };
    let progress = read_text(&host.paths.run.join("store.progress"));
    let (done, total) = progress
        .split_once(' ')
        .filter(|_| state == "saving")
        .unwrap_or(("0", "0"));
    let number = |text: &str| text.trim().parse::<u64>().unwrap_or(0);
    json!({ "state": state, "file": "store", "done": number(done), "total": number(total), "clock": host.uptime() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fake::{Pretend, done, failed},
        gpu::{
            self,
            tests::{machine, run},
        },
    };

    const SUM: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SIZE: usize = 50_000_000;

    /// With a NAS, and one model whose publisher says it is SIZE bytes with the sum SUM. Files have that sum
    /// when they are all 'm'.
    fn with_model(nas: Option<&Pretend>) -> Pretend {
        let mut host = machine().with_nas();
        if let Some(other) = nas {
            host = host.nas_of(other);
        }
        host.on("sha256sum", |_, _, input| {
            done(format!(
                "{} -",
                if input.iter().all(|b| *b == b'm') {
                    SUM.to_owned()
                } else {
                    "f".repeat(64)
                }
            ))
        });
        host.on("curl", |_, cmd, _| match cmd.line() {
            line if line.contains("DELETE") => done(""),
            line if line.contains("api.github.com") => {
                done("{\"runners\":[{\"name\":\"a\",\"id\":1}]}")
            }
            line if line.contains("hf.co/v2/") => done(format!(
                "{{\"layers\":[{{\"digest\":\"sha256:{SUM}\",\"size\":{SIZE}}}]}}"
            )),
            _ => failed(22, ""),
        });
        host.on("incus exec", |world, cmd, input| {
            let line = cmd.line();
            let Some(vm) = world
                .vms
                .get_mut(&cmd.argv[2])
                .filter(|vm| vm.state == "RUNNING")
            else {
                return failed(1, "not running");
            };
            let last = cmd.argv.last().expect("an argument").clone();
            let model = format!("/data/ollama/models/blobs/sha256-{SUM}");
            match &cmd.argv[5..] {
                [test, ..] if test == "test" && line.contains("-s") => {
                    if vm.files.contains_key(&last) {
                        done("")
                    } else {
                        failed(1, "")
                    }
                }
                [cat, ..] if cat == "cat" => vm.files.get(&last).map_or_else(
                    || failed(1, ""),
                    |b| crate::sys::Done {
                        stdout: b.clone(),
                        ..done("")
                    },
                ),
                [dd, ..] if dd == "dd" => {
                    vm.files
                        .insert(last.trim_start_matches("of=").into(), input.to_vec());
                    done("")
                }
                [mv, from, to] if mv == "mv" => {
                    let file = vm.files.remove(from).unwrap_or_default();
                    vm.files.insert(to.clone(), file);
                    done("")
                }
                _ if line.contains("ollama pull") => {
                    vm.files.entry(model).or_insert_with(|| vec![b'm'; SIZE]);
                    done("")
                }
                _ if line.contains("image inspect") => failed(1, ""),
                _ => done(""),
            }
        });
        host
    }
    fn saved(host: &Pretend) -> bool {
        host.world()
            .nas
            .contains_key(&format!("models/blobs/sha256-{SUM}"))
    }

    #[test]
    fn a_model_is_saved_and_another_machine_takes_it_from_the_nas() {
        let one = with_model(None);
        run(&one).expect("up");
        assert!(
            one.world()
                .spawned
                .contains(&"gh-console-store store-apply".to_owned())
        );
        one.store_apply().expect("saved");
        assert!(
            saved(&one)
                && one.noted(STATE).expect("a note").text == "saved"
                && !one.paths.stage.join("out").exists()
        );
        let two = with_model(Some(&one));
        run(&two).expect("up");
        assert_eq!(two.ran("dd bs=1M"), 1);
        assert!(
            two.file(gpu::VM, &format!("/data/ollama/models/blobs/sha256-{SUM}"))
                .is_some_and(|f| f.len() == SIZE)
        );
        assert_eq!(
            fs::read_dir(two.paths.stage.join("in"))
                .expect("a folder")
                .count(),
            0
        );
        two.store_apply().expect("fine");
        assert_eq!(two.ran("info=progress2"), 0, "it is there already");
    }

    #[test]
    fn a_damaged_copy_is_not_used_nor_made() {
        let one = with_model(None);
        one.world()
            .nas
            .insert(format!("models/blobs/sha256-{SUM}"), vec![b'x'; SIZE]);
        run(&one).expect("up");
        assert_eq!(
            (one.ran("dd bs=1M"), one.ran("ollama pull")),
            (0, 1),
            "downloaded instead"
        );
        let two = with_model(None);
        run(&two).expect("up");
        two.set_file(
            gpu::VM,
            &format!("/data/ollama/models/blobs/sha256-{SUM}"),
            "damaged",
        );
        assert!(two.store_apply().is_err() && !saved(&two));
        assert!(
            status(&two)["state"]
                .as_str()
                .expect("text")
                .contains("is not what its publisher has")
        );
    }

    #[test]
    fn saving_that_stops_halfway_is_told() {
        let host = with_model(None);
        assert!(host.store().is_err(), "nothing runs");
        host.note(STATE, "saving");
        write(&host.paths.run.join("store.progress"), "5 10").expect("written");
        assert_eq!(status(&host)["state"], "failed: it was interrupted");
        host.world().units.insert(UNIT.into(), "active".into());
        assert_eq!(
            (
                status(&host)["done"].as_u64(),
                status(&host)["total"].as_u64()
            ),
            (Some(5), Some(10))
        );
    }

    #[test]
    fn without_room_nothing_passes_through_this_machine() {
        let host = with_model(None);
        run(&host).expect("up");
        host.on("df", |_, _, _| done("Avail\n1000"));
        assert!(host.store_apply().is_err() && !saved(&host));
    }
}
