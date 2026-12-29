mod common;

use std::{fs, path::Path};

use assert_cmd::{Command, assert::Assert};
use common::*;
use predicates::{prelude::*, str::contains};
use tempfile::{NamedTempFile, tempdir};

/// Layer 1 adds, layer 2 replaces the config and deletes the key.
fn image() -> NamedTempFile {
    let base = tar(&[
        Dir("app/"),
        File("app/config", b"old"),
        File("app/key", b"secret"),
        Hardlink("app/copy", "app/config"),
        Symlink("app/link", "/etc/passwd"),
    ]);
    let top = tar(&[File("app/config", b"newer"), File("app/.wh.key", b"")]);
    write(&docker_archive(&[gzip(&base), top]))
}

fn run(image: &NamedTempFile, command: &str, args: &[&str]) -> Assert {
    Command::cargo_bin("drillcore").unwrap().arg(command).arg(image.path()).args(args).assert()
}

fn stdout(assert: Assert) -> String {
    String::from_utf8(assert.success().get_output().stdout.clone()).unwrap()
}

#[test]
fn report_names_the_wasted_files() {
    let image = image();
    run(&image, "report", &[])
        .success()
        .stdout(contains("app:1 (linux/amd64): 14 B in 2 layers"))
        .stdout(contains("6 B wasted in 1 file, efficiency 57.1 %"))
        .stdout(contains("/app/key  (layer 1, deleted by layer 2)"));
    let json: serde_json::Value = serde_json::from_str(&stdout(run(&image, "report", &["--json"]))).unwrap();
    // The old config does not count, because `copy` still shows it.
    assert_eq!((&json["schema"], &json["wasted_bytes"]), (&1.into(), &6.into()));
    assert_eq!(json["layers"][0]["wasted_bytes"], 6);
    assert_eq!(json["largest_wasted"][0]["deleted_by"], 2);
}

#[test]
fn limits_set_the_exit_code() {
    let image = image();
    run(&image, "report", &["--max-wasted", "6", "--min-efficiency", "57"]).success();
    run(&image, "report", &["--max-wasted", "5"]).code(1).stderr(contains("6 bytes wasted, allowed are 5"));
    run(&image, "report", &["--min-efficiency", "58%"]).code(1).stderr(contains("required is 58 %"));
    let exact = [tar(&[File("a", b"1234")]), tar(&[File("a", b"1")])];
    run(&write(&docker_archive(&exact)), "report", &["--min-efficiency", "20"]).success();
    run(&image, "report", &["--max-wasted", "x"]).code(2);
}

#[test]
fn limits_count_even_if_the_output_is_not_read() {
    let image = image();
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin!("drillcore"))
        .args(["report", image.path().to_str().unwrap(), "--max-wasted", "5"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    assert_eq!(child.wait().unwrap().code(), Some(1));
}

#[cfg(unix)]
#[test]
fn nobody_has_to_read_the_messages() {
    let image = image();
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin!("drillcore"))
        .args(["report", image.path().to_str().unwrap(), "--max-wasted", "5"])
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    drop(child.stderr.take());
    assert_eq!(child.wait().unwrap().code(), Some(1));
}

#[test]
fn ls_filters_by_state_and_layer() {
    let image = image();
    let names = |args: &[&str]| -> Vec<String> {
        let args = [args, &["--json"]].concat();
        let files: Vec<serde_json::Value> = serde_json::from_str(&stdout(run(&image, "ls", &args))).unwrap();
        files.iter().map(|f| format!("{} {}", f["layer"], f["path"].as_str().unwrap())).collect()
    };
    assert_eq!(names(&[]), ["1 /app", "2 /app/config", "1 /app/copy", "1 /app/link"]);
    assert_eq!(names(&["--buried", "--by-size"]), ["1 /app/key", "1 /app/config"]);
    assert_eq!(names(&["--layer", "2"]), ["2 /app/config"]);
    assert_eq!(names(&["app/config", "--layer", "1"]), ["1 /app/config"]);
    run(&image, "ls", &["--buried"]).stdout(contains("/app/config  (layer 1, replaced by layer 2)"));
    run(&image, "ls", &["--layer", "3"]).code(2).stderr(contains("layers 1 to 2"));
    run(&image, "ls", &["/nope"]).code(2).stderr(contains("no layer contains /nope"));
    run(&image, "ls", &["app/key"])
        .success()
        .stdout("")
        .stderr(contains("layer 1 has it, deleted by layer 2"));
}

#[test]
fn links_and_unlisted_directories_are_explained() {
    let layers =
        [tar(&[Symlink("bin", "usr/bin\nforged"), File("dir/x", b"1")]), tar(&[File(".wh.dir", b"")])];
    let (image, dest) = (write(&docker_archive(&layers)), tempdir().unwrap());
    let link = || contains("/bin is a symbolic link to usr/bin\\u{a}forged").and(contains("\nforged").not());
    run(&image, "cat", &["/bin/sh"]).code(2).stderr(link());
    let output = ["-o", dest.path().to_str().unwrap()];
    run(&image, "extract", &[&["/bin"], &output[..]].concat()).code(2).stderr(link());
    run(&image, "extract", &[&["/dir"], &output[..]].concat())
        .code(2)
        .stderr(contains("layer 1 has /dir/x, deleted by layer 2, use --layer 1"));
}

#[test]
fn cat_reads_any_version() {
    let image = image();
    run(&image, "cat", &["/app/config"]).success().stdout("newer");
    run(&image, "cat", &["app/config", "--layer", "1"]).success().stdout("old");
    run(&image, "cat", &["app/copy"]).success().stdout("old");
    run(&image, "cat", &["app/key", "--layer", "1"]).success().stdout("secret");
    run(&image, "cat", &["app/key"])
        .code(2)
        .stdout("")
        .stderr(contains("layer 1 has it, deleted by layer 2, use --layer 1"));
    run(&image, "cat", &["app"]).code(2).stderr(contains("is a directory"));
    run(&image, "cat", &["app/link"]).code(2).stderr(contains("symbolic link to /etc/passwd"));
}

#[test]
fn extract_writes_a_directory() {
    let (image, dest) = (image(), tempdir().unwrap());
    let read = |name: &str| fs::read_to_string(dest.path().join("app").join(name)).ok();
    let args = ["/app", "-o", dest.path().to_str().unwrap()];
    run(&image, "extract", &args)
        .success()
        .stderr(contains("2 files written").and(contains("1 without content")));
    assert_eq!([read("config"), read("copy")], [Some("newer".into()), Some("old".into())]);
    assert_eq!((read("key"), dest.path().join("app/link").symlink_metadata().is_ok()), (None, false));

    run(&image, "extract", &args).code(2).stderr(contains("use --force"));
    run(&image, "extract", &[&args[..], &["--layer", "1", "--force"]].concat()).success();
    assert_eq!([read("config"), read("key")], [Some("old".into()), Some("secret".into())]);
}

#[test]
fn one_bad_file_does_not_stop_the_extraction() {
    let layer = tar(&[File("a", b"1"), Sparse("s"), Dir("d."), File("z", b"2")]);
    let (image, dest) = (write(&docker_archive(&[layer])), tempdir().unwrap());
    let result = run(&image, "extract", &["/", "-o", dest.path().to_str().unwrap()]).code(2);
    let result =
        result.stderr(contains("reading sparse files is not supported").and(contains("2 files written")));
    if cfg!(windows) {
        result.stderr(contains("/d.: Windows does not allow the name"));
    }
    assert_eq!(fs::read_to_string(dest.path().join("z")).unwrap(), "2");
    run(&image, "cat", &["s"]).code(2).stderr(contains("sparse"));
}

#[test]
fn hostile_names_cannot_leave_the_destination_or_reach_the_terminal() {
    let layer = tar(&[
        File("../../up", b"1"),
        File("/abs", b"2"),
        Symlink("out", "../.."),
        // This leads through the link above, but only inside the image.
        File("out/file", b"3"),
        File("esc\x1b[2J", b"4"),
    ]);
    let (image, outer) = (write(&docker_archive(&[layer])), tempdir().unwrap());
    let dest = outer.path().join("a/b");
    let _ = run(&image, "extract", &["/", "-o", dest.to_str().unwrap()]);
    assert_eq!(fs::read_to_string(dest.join("up")).unwrap(), "1");
    assert_eq!(fs::read_to_string(dest.join("abs")).unwrap(), "2");
    assert_eq!(fs::read_to_string(dest.join("file")).unwrap(), "3");
    let entries = |dir: &Path| fs::read_dir(dir).unwrap().count();
    assert_eq!((entries(outer.path()), entries(&outer.path().join("a"))), (1, 1));
    for args in [&[][..], &["--json"]] {
        run(&image, "ls", args).success().stdout(contains("\x1b").not().and(contains("1b")));
    }
}

#[test]
fn wrong_input_is_reported() {
    run(&write(b"text"), "report", &[]).code(2).stderr(contains("cannot open").and(contains("tar archive")));
}

#[test]
fn unknown_targets_are_explained() {
    let command = |args: &[&str]| {
        // Without a search path no engine is found.
        let empty = tempdir().unwrap();
        Command::cargo_bin("drillcore").unwrap().env("PATH", empty.path()).arg("report").args(args).assert()
    };
    // Windows also searches its own directory, and docker can be there.
    if !cfg!(windows) {
        command(&["nginx"]).code(2).stderr(contains("docker or podman or nerdctl is not installed"));
    }
    command(&["nginx", "--engine", "podman"]).code(2).stderr(contains("podman is not installed"));
    command(&["missing.tar"]).code(2).stderr(contains("cannot open missing.tar"));
    command(&["--", "-o"]).code(2).stderr(contains("not an image name"));
    // An engine means an image, even if there is a file of that name.
    command(&["src", "--engine", "nerdctl"]).code(2).stderr(contains("nerdctl is not installed"));
    command(&["src"]).code(2).stderr(contains("src is a local file"));
}

/// A directory with a `docker` that is really a shell. `docker save NAME` runs the script `save` there.
/// A script that tests write and start themselves can fail while other tests start programs.
#[cfg(unix)]
fn fake_docker(script: &str) -> (tempfile::TempDir, std::process::Command) {
    let dir = tempdir().unwrap();
    std::os::unix::fs::symlink("/bin/sh", dir.path().join("docker")).unwrap();
    fs::write(dir.path().join("save"), script).unwrap();
    let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin!("drillcore"));
    let path = format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap());
    command.env("PATH", path).current_dir(dir.path()).args(["report", "app"]);
    (dir, command)
}

#[cfg(unix)]
#[test]
fn problems_of_the_engine_are_reported() {
    let archive = docker_archive(&[tar(&[File("a", b"1")])]);
    let run = |script: &str, archive: &[u8]| {
        let (dir, command) = fake_docker(script);
        fs::write(dir.path().join("image"), archive).unwrap();
        Command::from_std(command).assert()
    };
    let save = "test \"$*\" = app:latest && cat image";
    run(save, &archive).success().stdout(contains("1 B in 1 layer"));
    run(save, &archive[..700]).code(2).stderr(contains("cannot use the export of app"));
    run("cat image; printf 'f\\374r' >&2; exit 3", &archive)
        .code(2)
        .stderr(contains("docker cannot export").and(contains("f\u{fffd}r")));
    run("exit 3", &archive).code(2).stderr(contains("exit status: 3"));
}

#[cfg(unix)]
#[test]
fn a_signal_also_stops_the_engine() {
    use std::{process, thread::sleep, time::Duration};
    let (dir, mut command) = fake_docker("echo $$ > pid; exec sleep 60");
    let mut child = command.spawn().unwrap();
    let engine = (0..200)
        .find_map(|_| {
            sleep(Duration::from_millis(50));
            fs::read_to_string(dir.path().join("pid")).ok().filter(|pid| pid.ends_with('\n'))
        })
        .unwrap();
    let kill = |arguments: &str| {
        process::Command::new("sh").args(["-c", &format!("kill {arguments}")]).status().unwrap().success()
    };
    assert!(kill(&child.id().to_string()));
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert!(!kill(&format!("-0 {}", engine.trim())));
}

/// Runs the interface in a real terminal, made by the `script` command of Linux.
#[cfg(target_os = "linux")]
#[test]
fn the_terminal_is_restored() {
    use std::{io::Write, process, thread::sleep, time::Duration};
    let image = image();
    let program = assert_cmd::cargo::cargo_bin!("drillcore");
    for (wrapper, input, code) in [("", "q", 0), ("timeout --foreground --preserve-status 1", "", 130)] {
        let run = format!("stty rows 24 cols 80; {wrapper} {} {}", program.display(), image.path().display());
        let mut child = process::Command::new("script")
            .args(["-qec", &run, "/dev/null"])
            .env("SHELL", "/bin/sh")
            .stdin(process::Stdio::piped())
            .stdout(process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        sleep(Duration::from_millis(500));
        stdin.write_all(input.as_bytes()).unwrap();
        stdin.flush().unwrap();
        let output = child.wait_with_output().unwrap();
        drop(stdin);
        let screen = String::from_utf8_lossy(&output.stdout);
        let (enter, leave) = (screen.find("\x1b[?1049h"), screen.rfind("\x1b[?1049l"));
        assert!(enter.is_some() && enter < leave, "{screen}");
        assert!(screen.contains("app:1") && screen.contains("\x1b[?25h"), "{screen}");
        assert_eq!(output.status.code(), Some(code), "{screen}");
    }
}

/// Run with `cargo test -- --ignored`.
#[test]
#[ignore = "needs a running docker"]
fn images_come_from_docker() {
    let docker = |args: &[&str]| std::process::Command::new("docker").args(args).output().unwrap();
    let root = write(&tar(&[File("hello", b"from docker")]));
    assert!(docker(&["import", root.path().to_str().unwrap(), "drillcore-test:1"]).status.success());
    let command = |args: &[&str]| Command::cargo_bin("drillcore").unwrap().args(args).assert();
    command(&["cat", "drillcore-test:1", "/hello"]).success().stdout("from docker");
    docker(&["rmi", "drillcore-test:1"]);
    command(&["cat", "drillcore-test:1", "/hello"]).code(2).stderr(contains("docker cannot export"));
}

/// A signal that is ignored when the program starts, as with `nohup`, stays ignored.
#[cfg(target_os = "linux")]
#[test]
fn nohup_works() {
    use std::{io::Read, process};
    // More than fits into a pipe, so the program is still running when the signal comes.
    let image = write(&docker_archive(&[tar(&[File("big", &vec![b'x'; 1 << 20])])]));
    for (prefix, whole) in [("trap '' HUP;", true), ("", false)] {
        let program = assert_cmd::cargo::cargo_bin!("drillcore");
        let script = format!("{prefix} exec {} cat {} big", program.display(), image.path().display());
        let mut command = process::Command::new("sh");
        let mut child = command.args(["-c", &script]).stdout(process::Stdio::piped()).spawn().unwrap();
        let mut output = child.stdout.take().unwrap();
        output.read_exact(&mut [0]).unwrap();
        let kill = format!("kill -HUP {}", child.id());
        assert!(process::Command::new("sh").args(["-c", &kill]).status().unwrap().success());
        if !whole {
            assert_eq!(child.wait().unwrap().code(), Some(130));
            continue;
        }
        let mut rest = Vec::new();
        output.read_to_end(&mut rest).unwrap();
        assert_eq!((rest.len(), child.wait().unwrap().code()), ((1 << 20) - 1, Some(0)));
    }
}

#[test]
fn a_hard_link_to_a_deleted_file_ships_nothing() {
    let top = tar(&[File(".wh.a", b""), Hardlink("n", "a"), File("new", b"1")]);
    let (image, dest) = (write(&docker_archive(&[tar(&[File("a", b"old")]), top])), tempdir().unwrap());
    let missing = contains("/n is not visible in the final image").and(contains("--layer").not());
    run(&image, "cat", &["/n"]).code(2).stderr(missing);
    let link = contains("/n is a hard link to a file that layer 2 deleted");
    run(&image, "cat", &["/n", "--layer", "2"]).code(2).stderr(link);
    let output = dest.path().to_str().unwrap();
    run(&image, "extract", &["/", "--layer", "2", "-o", output])
        .success()
        .stderr(contains("1 file written").and(contains("1 without content skipped")));
}
