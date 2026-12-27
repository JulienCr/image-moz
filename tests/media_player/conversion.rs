//! What macOS does not read, played once FFmpeg has converted it. `main` gives the converted files
//! a folder of their own.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::Context;
use image_moz::media::{Failure, Phase, Player};
use image_moz::preview::PreviewState;

use super::cases::*;

pub const ALL: &[(&str, fn())] = &[
    ("an_mkv_converts_then_plays", an_mkv_converts_then_plays),
    ("a_picture_macos_cannot_show_is_converted_and_a_sound_is_not", a_picture_macos_cannot_show_is_converted_and_a_sound_is_not),
    ("a_second_opening_uses_the_cache", a_second_opening_uses_the_cache),
    ("switching_files_stops_the_conversion", switching_files_stops_the_conversion),
    ("a_corrupt_mp4_is_unreadable", a_corrupt_mp4_is_unreadable),
    ("a_file_still_being_written_is_not_converted", a_file_still_being_written_is_not_converted),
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
    let mut converted = false;
    until("the player to be ready", || match player.status().phase {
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
        Phase::Loading => false,
    });
    failure.unwrap()
}

fn an_mkv_converts_then_plays() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["h264_aac.mkv", "vp9_opus.webm", "av1_opus.webm"] {
        let (player, _) = open(&own_copy(dir.path(), name), false);
        assert!(converts_until_ready(&player), "{name}");
        assert_eq!(player.status().size, Some((160, 90)), "{name}");
        let frame = frame_where(&player, |_| true);
        assert!(near(rgb(&frame, 10, 45), [255, 0, 0]) && near(rgb(&frame, 150, 45), [0, 0, 255]), "{name}");
    }
    let (player, _) = open(&own_copy(dir.path(), "audio_only.mkv"), true);
    assert!(converts_until_ready(&player));
    assert_eq!(player.status().size, None);
    until("the end of the sound", || player.status().ended);
}

fn a_picture_macos_cannot_show_is_converted_and_a_sound_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let vp9 = dir.path().join("vp9.mp4");
    ffmpeg(&["-i", fixture("vp9_opus.webm").to_str().unwrap(), "-c", "copy"], &vp9);
    let (player, _) = open(&vp9, false);
    assert!(converts_until_ready(&player));
    assert_eq!(player.status().size, Some((160, 90)));
    assert!(near(rgb(&frame_where(&player, |_| true), 10, 45), [255, 0, 0]));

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

fn switching_files_stops_the_conversion() {
    let dir = tempfile::tempdir().unwrap();
    let long = dir.path().join("long.mkv");
    ffmpeg(&["-f", "lavfi", "-i", "testsrc2=s=640x360:d=60", "-c:v", "mpeg4"], &long);
    let before = count(".mp4");
    let (player, _) = open(&long, true);
    until("a conversion under way", || match player.status().phase {
        Phase::Converting(percent) => percent > 0 && count(".part") == 1,
        Phase::Loading => false,
        other => panic!("{other:?}"),
    });
    drop(player);
    let dropped = Instant::now();
    until("the partial file to go", || count(".part") == 0);
    assert!(dropped.elapsed() < Duration::from_secs(2), "{:?}", dropped.elapsed());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(count(".mp4"), before, "stopped, not finished");
}

fn a_corrupt_mp4_is_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let junk = dir.path().join("junk.mp4");
    fs::write(&junk, b"definitely not a movie, just text pretending").unwrap();
    settle(&junk);
    let (player, _) = open(&junk, true);
    assert_eq!(failure(&player), Failure::Unreadable(UNREADABLE.into()));
}

fn a_file_still_being_written_is_not_converted() {
    let dir = tempfile::tempdir().unwrap();
    let path = own_copy(dir.path(), "h264_aac.mkv");
    let before = converted_files().len();
    let write = || {
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now()).unwrap();
    };
    write();
    let (player, _) = open(&path, false);
    let start = Instant::now();
    // Longer than the quiet a conversion waits for.
    while start.elapsed() < Duration::from_secs(5) {
        write();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(player.status().phase, Phase::Loading);
    }
    assert_eq!(converted_files().len(), before);
    assert!(converts_until_ready(&player), "once left alone");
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

/// FFmpeg is looked up in the environment, which only a process of its own can change safely.
fn without_ffmpeg_only_what_needs_it_asks_for_it() {
    const NAME: &str = "without_ffmpeg_only_what_needs_it_asks_for_it";
    if std::env::var_os("IMAGE_MOZ_FFMPEG_DIR").is_none_or(|dir| dir != "/nonexistent") {
        let binary = std::env::current_exe().unwrap();
        let mut again = Command::new(binary);
        again.args(["--exact", NAME]).env("IMAGE_MOZ_FFMPEG_DIR", "/nonexistent");
        let output = again.output().unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && said.contains("1 passed"), "{said}");
        return;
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
}
