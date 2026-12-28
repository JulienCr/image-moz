//! What macOS does not read, played once FFmpeg has converted it. `main` gives the converted files
//! a folder of their own.

use std::fs::{self, OpenOptions, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::Context;
use image_moz::media::{Failure, Phase, Player};
use image_moz::preview::PreviewState;

use super::cases::*;

pub const ALL: &[(&str, fn())] = &[
    ("an_mkv_converts_then_plays", an_mkv_converts_then_plays),
    ("a_webm_is_encoded_then_plays", a_webm_is_encoded_then_plays),
    ("a_file_macos_refuses_is_converted_even_after_a_bad_cache", a_file_macos_refuses_is_converted_even_after_a_bad_cache),
    ("a_picture_macos_cannot_show_is_converted_and_a_sound_is_not", a_picture_macos_cannot_show_is_converted_and_a_sound_is_not),
    ("a_second_opening_uses_the_cache", a_second_opening_uses_the_cache),
    ("switching_files_stops_the_conversion", switching_files_stops_the_conversion),
    ("a_corrupt_mp4_is_unreadable", a_corrupt_mp4_is_unreadable),
    ("a_file_still_being_written_is_not_converted", a_file_still_being_written_is_not_converted),
    ("a_file_changed_after_its_conversion_waits_longer", a_file_changed_after_its_conversion_waits_longer),
    ("a_player_dropped_during_the_probe_starts_no_ffmpeg", a_player_dropped_during_the_probe_starts_no_ffmpeg),
    ("commands_sent_while_converting_apply_once_ready", commands_sent_while_converting_apply_once_ready),
    ("two_players_on_one_mkv_both_play_and_leave_one_file", two_players_on_one_mkv_both_play_and_leave_one_file),
    ("without_ffmpeg_only_what_needs_it_asks_for_it", without_ffmpeg_only_what_needs_it_asks_for_it),
];

const UNREADABLE: &str = "Fichier multimédia illisible ou incomplet";
const INSTALL: &str = "Format non lu par macOS. Installez FFmpeg : `brew install ffmpeg`";

/// The names in the folder of the converted files, which may not exist yet.
fn converted_files() -> Vec<String> {
    let dir = std::env::var_os("IMAGE_MOZ_MEDIA_CACHE_DIR").expect("set by main");
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
}

fn count(extension: &str) -> usize {
    converted_files().iter().filter(|name| name.ends_with(extension)).count()
}

/// Dates a file as one that nothing writes any more.
fn settle(path: &Path) {
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();
}

/// A copy of a fixture that no earlier case has converted.
fn own_copy(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    fs::copy(fixture(name), &path).unwrap();
    settle(&path);
    path
}

fn ffmpeg(args: &[&str], path: &Path) {
    let status = Command::new("ffmpeg").args(["-nostdin", "-v", "error", "-y"]).args(args).arg(path).status();
    assert!(status.expect("FFmpeg is needed: brew install ffmpeg").success(), "{args:?}");
    settle(path);
}

/// Waits for the player to be ready, and says whether it converted on the way.
fn converts_until_ready(player: &Player) -> bool {
    ready_within(player, "the player to be ready")
}

/// As [`converts_until_ready`], for what `h264_videotoolbox` or the AAC encoder has to encode.
fn encodes_until_ready(player: &Player, name: &str) -> bool {
    ready_within(player, &format!("the encoding of {name} to end (it can hang on a virtual Mac)"))
}

fn ready_within(player: &Player, what: &str) -> bool {
    let mut converted = false;
    until(what, || match player.status().phase {
        Phase::Converting(percent) => {
            assert!(percent <= 99, "{percent}");
            converted = true;
            false
        }
        Phase::Failed(failure) => panic!("failed: {failure:?}"),
        phase => phase == Phase::Ready,
    });
    converted
}

fn failure(player: &Player) -> Failure {
    let mut failure = None;
    until("a failure", || match player.status().phase {
        Phase::Failed(why) => {
            failure = Some(why);
            true
        }
        Phase::Converting(_) => panic!("converting what cannot be"),
        Phase::Ready => panic!("should not load"),
        Phase::Loading | Phase::AwaitingSource => false,
    });
    failure.unwrap()
}

fn assert_red_and_blue(player: &Player, name: &str) {
    assert_eq!(player.status().size, Some((160, 90)), "{name}");
    let frame = frame_where(player, |_| true);
    assert!(near(rgb(&frame, 10, 45), [255, 0, 0]) && near(rgb(&frame, 150, 45), [0, 0, 255]), "{name}");
}

/// Copied as it is, nothing to encode.
fn an_mkv_converts_then_plays() {
    let dir = tempfile::tempdir().unwrap();
    let (player, _) = open(&own_copy(dir.path(), "h264_aac.mkv"), false);
    assert!(converts_until_ready(&player));
    assert_red_and_blue(&player, "h264_aac.mkv");
}

fn a_webm_is_encoded_then_plays() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["vp9_opus.webm", "av1_opus.webm"] {
        let (player, _) = open(&own_copy(dir.path(), name), false);
        assert!(encodes_until_ready(&player, name), "{name}");
        assert_red_and_blue(&player, name);
    }
    let (player, _) = open(&own_copy(dir.path(), "audio_only.mkv"), true);
    assert!(encodes_until_ready(&player, "audio_only.mkv"));
    assert_eq!(player.status().size, None);
    until("the end of the sound", || player.status().ended);
}

/// An MKV under another name: `AVPlayer` is tried, refuses, and FFmpeg takes over.
fn a_file_macos_refuses_is_converted_even_after_a_bad_cache() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("disguised.mp4");
    fs::copy(fixture("h264_aac.mkv"), &path).unwrap();
    settle(&path);
    let before = converted_files();
    let (player, _) = open(&path, false);
    assert!(converts_until_ready(&player));
    assert_red_and_blue(&player, "refused");
    drop(player);

    let made: Vec<String> = converted_files().into_iter().filter(|name| !before.contains(name)).collect();
    assert_eq!(made.len(), 1, "{made:?}");
    let cached = PathBuf::from(std::env::var_os("IMAGE_MOZ_MEDIA_CACHE_DIR").unwrap()).join(&made[0]);
    fs::write(&cached, b"no longer a movie").unwrap();
    let (player, _) = open(&path, false);
    assert!(converts_until_ready(&player), "converted once more");
    assert_red_and_blue(&player, "after a bad cache");
    assert_eq!(converted_files().len(), before.len() + 1);
}

fn a_picture_macos_cannot_show_is_converted_and_a_sound_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let vp9 = dir.path().join("vp9.mp4");
    ffmpeg(&["-i", fixture("vp9_opus.webm").to_str().unwrap(), "-c", "copy"], &vp9);
    let (player, _) = open(&vp9, false);
    assert!(encodes_until_ready(&player, "VP9 in MP4"));
    assert_red_and_blue(&player, "vp9.mp4");

    let cover = dir.path().join("cover.png");
    ffmpeg(&["-f", "lavfi", "-i", "color=s=64x64", "-frames:v", "1"], &cover);
    let with_cover = dir.path().join("cover.mp3");
    let (tone, cover) = (fixture("tone.wav"), cover.to_str().unwrap().to_owned());
    let inputs = ["-i", tone.to_str().unwrap(), "-i", &cover, "-map", "0", "-map", "1"];
    ffmpeg(&[&inputs[..], &["-c:v", "png", "-disposition:v", "attached_pic"]].concat(), &with_cover);
    for path in [own_copy(dir.path(), "sound_only.mp4"), with_cover] {
        let (player, _) = open(&path, false);
        assert!(!converts_until_ready(&player), "{}", path.display());
        assert_eq!(player.status().size, None, "{}", path.display());
    }
}

fn a_second_opening_uses_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let path = own_copy(dir.path(), "h264_aac.mkv");
    let before = count(".mp4");
    let (first, _) = open(&path, false);
    assert!(converts_until_ready(&first));
    drop(first);
    let (second, _) = open(&path, false);
    assert!(!converts_until_ready(&second));
    assert_eq!(second.status().size, Some((160, 90)));
    assert_eq!(count(".mp4"), before + 1);
}

/// Set in a process that [`run_again`] started.
const AGAIN: &str = "IMAGE_MOZ_TEST_AGAIN";

fn is_again() -> bool {
    std::env::var_os(AGAIN).is_some()
}

/// Runs the case `name` in a process of its own that looks for FFmpeg in `tools` only, which only a
/// new environment can say safely.
fn run_again(name: &str, tools: &Path) {
    let mut again = Command::new(std::env::current_exe().unwrap());
    again.args(["--exact", name]).env("IMAGE_MOZ_FFMPEG_DIR", tools).env(AGAIN, "1");
    let output = again.output().unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && said.contains("1 passed"), "{said}");
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\ndir=$(dirname \"$0\")\n{body}\n")).unwrap();
    fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
}

fn installed(tool: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap();
    let found = std::env::split_paths(&path).map(|folder| folder.join(tool)).find(|p| p.is_file());
    found.expect("FFmpeg is needed: brew install ffmpeg")
}

/// The folder the current process looks for FFmpeg in.
fn tools_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("IMAGE_MOZ_FFMPEG_DIR").expect("set by run_again"))
}

/// With an FFmpeg that starts its file and then never ends, so that nothing rests on its speed.
fn switching_files_stops_the_conversion() {
    if !is_again() {
        let tools = tempfile::tempdir().unwrap();
        symlink(installed("ffprobe"), tools.path().join("ffprobe")).unwrap();
        let body = "for last; do :; done\nprintf part > \"${last#file:}\"\necho out_time_us=400000\nexec /bin/sleep 600";
        script(&tools.path().join("ffmpeg"), body);
        return run_again("switching_files_stops_the_conversion", tools.path());
    }
    let dir = tempfile::tempdir().unwrap();
    let (player, _) = open(&own_copy(dir.path(), "h264_aac.mkv"), true);
    until("a conversion under way", || match player.status().phase {
        Phase::Converting(percent) => percent > 0,
        Phase::Loading => false,
        other => panic!("{other:?}"),
    });
    assert_eq!(count(".part"), 1);
    drop(player);
    until("the partial file to go", || count(".part") == 0);
    assert_eq!(count(".mp4"), 0, "stopped, not finished");
}

fn a_player_dropped_during_the_probe_starts_no_ffmpeg() {
    if !is_again() {
        let tools = tempfile::tempdir().unwrap();
        // Answers once told to, well within the 20 s a probe is given.
        let slow = format!(
            "echo probe >> \"$dir/probes\"\nn=0\nwhile [ ! -e \"$dir/answer\" ] && [ $n -lt 300 ]; do sleep 0.05; n=$((n+1)); done\nexec \"{}\" \"$@\"",
            installed("ffprobe").display()
        );
        script(&tools.path().join("ffprobe"), &slow);
        script(&tools.path().join("ffmpeg"), "exit 1");
        return run_again("a_player_dropped_during_the_probe_starts_no_ffmpeg", tools.path());
    }
    let tools = tools_dir();
    let dir = tempfile::tempdir().unwrap();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    let player = Player::open(&own_copy(dir.path(), "h264_aac.mkv"), SILENT, true, wake.clone());
    until("the probe", || tools.join("probes").exists());
    drop(player);
    fs::write(tools.join("answer"), b"").unwrap();
    until("the thread to exit", || Arc::strong_count(&wake) == 1);
    // A conversion starts with a probe of its own, so a single one means none was started.
    assert_eq!(fs::read_to_string(tools.join("probes")).unwrap().lines().count(), 1);
}

fn a_corrupt_mp4_is_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let junk = dir.path().join("junk.mp4");
    fs::write(&junk, b"definitely not a movie, just text pretending").unwrap();
    settle(&junk);
    let (player, _) = open(&junk, true);
    assert_eq!(failure(&player), Failure::Unreadable(UNREADABLE.into()));
}

fn date(path: &Path, at: SystemTime) {
    OpenOptions::new().write(true).open(path).unwrap().set_modified(at).unwrap();
}

fn a_file_still_being_written_is_not_converted() {
    let dir = tempfile::tempdir().unwrap();
    let path = own_copy(dir.path(), "h264_aac.mkv");
    let before = converted_files().len();
    date(&path, SystemTime::now());
    let (player, _) = open(&path, false);
    let (start, mut written, mut told) = (Instant::now(), Instant::now(), false);
    // Longer than the quiet a conversion waits for.
    while start.elapsed() < Duration::from_secs(5) {
        date(&path, SystemTime::now());
        written = Instant::now();
        std::thread::sleep(Duration::from_millis(200));
        let phase = player.status().phase;
        // A stall of the machine is a quiet file: nothing left to check.
        if written.elapsed() >= Duration::from_secs(2) {
            return;
        }
        told |= phase == Phase::AwaitingSource;
        assert!(matches!(phase, Phase::Loading | Phase::AwaitingSource), "{phase:?}");
    }
    assert!(told, "the wait is told");
    assert_eq!(converted_files().len(), before);
    assert!(converts_until_ready(&player), "once left alone, {:?} ago", written.elapsed());
}

/// The app reloads at each change, so the next player must remember, whatever the date says.
fn a_file_changed_after_its_conversion_waits_longer() {
    let dir = tempfile::tempdir().unwrap();
    let path = own_copy(dir.path(), "h264_aac.mkv");
    let (player, _) = open(&path, false);
    assert!(converts_until_ready(&player));
    drop(player);
    date(&path, SystemTime::now() - Duration::from_secs(1800));

    let opened = Instant::now();
    let (player, _) = open(&path, false);
    let mut told = false;
    until("the second conversion", || match player.status().phase {
        Phase::AwaitingSource => {
            told = true;
            false
        }
        Phase::Loading => false,
        _ => true,
    });
    assert!(told && opened.elapsed() >= Duration::from_secs(5), "{:?}", opened.elapsed());
    converts_until_ready(&player);
}

fn commands_sent_while_converting_apply_once_ready() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steps.mkv");
    ffmpeg(&["-i", fixture("steps.mp4").to_str().unwrap(), "-c", "copy"], &path);
    let (player, _) = open(&path, true);
    player.set_target_size((80, 45));
    player.set_volume(SILENT);
    player.pause();
    player.seek(Duration::from_millis(800));
    assert!(converts_until_ready(&player));
    let frame = frame_where(&player, |f| near(rgb(f, 40, 22), [0, 0, 255]));
    assert_eq!(frame.size, [80, 45]);
    std::thread::sleep(Duration::from_millis(300));
    let status = player.status();
    assert!(!status.playing && !status.ended, "{status:?}");
    assert_eq!(status.position, Duration::from_millis(800));
}

/// The preview and the separate window on one file.
fn two_players_on_one_mkv_both_play_and_leave_one_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = own_copy(dir.path(), "h264_aac.mkv");
    let before = count(".mp4");
    let (first, _) = open(&path, true);
    let (second, _) = open(&path, true);
    converts_until_ready(&first);
    converts_until_ready(&second);
    until("both ends", || first.status().ended && second.status().ended);
    assert_eq!((count(".mp4"), count(".part")), (before + 1, 0));
}

fn without_ffmpeg_only_what_needs_it_asks_for_it() {
    if !is_again() {
        return run_again("without_ffmpeg_only_what_needs_it_asks_for_it", Path::new("/nonexistent"));
    }
    let dir = tempfile::tempdir().unwrap();
    let mkv = own_copy(dir.path(), "h264_aac.mkv");
    let (player, _) = open(&mkv, true);
    assert_eq!(failure(&player), Failure::Unavailable(INSTALL.into()));

    let ctx = Context::default();
    let mut preview = PreviewState::open(&ctx, 0, mkv, None);
    preview.set_volume(SILENT);
    until("the preview to say it", || {
        preview.poll(&ctx);
        preview.error.is_some()
    });
    assert_eq!(preview.error, Some(Failure::Unavailable(INSTALL.into())));
    assert!(!preview.has_player());

    let (player, _) = open(&fixture("h264_aac.mp4"), false);
    ready(&player);

    // A picture only FFmpeg decodes, in a file macOS opens: what the documentation says of it.
    let vp9 = dir.path().join("vp9.mp4");
    ffmpeg(&["-i", fixture("vp9_opus.webm").to_str().unwrap(), "-c", "copy"], &vp9);
    let mut preview = PreviewState::open(&ctx, 0, vp9, None);
    preview.set_volume(SILENT);
    until("the preview to say so", || {
        preview.poll(&ctx);
        preview.error.is_some()
    });
    let said = Failure::Unreadable("Aucune image lisible dans cette vidéo".into());
    assert_eq!(preview.error, Some(said));
    assert!(!preview.has_player(), "nor any sound");
}
