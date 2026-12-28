//! What only `AVPlayer` needs checking, on macOS.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use dispatch2::DispatchQueue;
use image_moz::media::{Phase, Player};

use super::cases::*;

pub const ALL: &[(&str, fn())] = &[
    ("a_rotated_video_plays_upright", a_rotated_video_plays_upright),
    ("h265_and_prores_play_with_a_picture_without_ffmpeg", h265_and_prores_play_with_a_picture_without_ffmpeg),
    ("a_finished_video_redraws_and_playing_from_its_end_ends", a_finished_video_redraws_and_playing_from_its_end_ends),
    ("two_players_on_one_file_are_independent", two_players_on_one_file_are_independent),
    ("dropping_never_waits_for_the_main_thread", dropping_never_waits_for_the_main_thread),
];

fn h265_and_prores_play_with_a_picture_without_ffmpeg() {
    for name in ["h265_aac.mov", "prores.mov"] {
        let (player, _) = open(&fixture(name), false);
        until(name, || match player.status().phase {
            Phase::Loading => false,
            Phase::Ready => true,
            other => panic!("{name}: {other:?}"),
        });
        assert_eq!(player.status().size, Some((160, 90)), "{name}");
        // Both are red on the left.
        let frame = frame_where(&player, |_| true);
        assert!(near(rgb(&frame, 10, 45), [255, 0, 0]), "{name}");
    }
}

fn a_rotated_video_plays_upright() {
    let (player, _) = open(&fixture("rot90.mp4"), false);
    ready(&player);
    assert_eq!(player.status().size, Some((90, 160)));
    let frame = frame_where(&player, |_| true);
    assert_eq!(frame.size, [90, 160]);
    assert!(near(rgb(&frame, 45, 40), [255, 0, 0]) && near(rgb(&frame, 45, 120), [0, 0, 255]));
    assert!(near(rgb(&frame, 82, 80), [0, 128, 0]), "the top of the stored picture is on the right");
    player.set_target_size((45, 80));
    assert_eq!(frame_where(&player, |f| f.size[0] != 90).size, [45, 80]);
}

fn a_finished_video_redraws_and_playing_from_its_end_ends() {
    let (player, _) = open(&fixture("h264_aac.mp4"), true);
    ready(&player);
    until("the end", || player.status().ended);
    player.set_target_size((40, 40));
    frame_where(&player, |f| f.size[0] == 40);

    // At the end without having played to it: `play` must not stay "playing" for ever.
    player.seek(Duration::from_millis(200));
    player.seek(player.status().duration);
    std::thread::sleep(Duration::from_millis(300));
    player.play();
    until("the end again", || player.status().ended && !player.status().playing);
}

fn two_players_on_one_file_are_independent() {
    let (first, _) = open(&fixture("tone.wav"), false);
    let (second, _) = open(&fixture("tone.wav"), false);
    ready(&first);
    ready(&second);
    // Both started only once both are ready, so that neither can end before the pause.
    first.play();
    second.play();
    first.pause();
    until("the second one to end", || second.status().ended);
    assert!(!first.status().ended && !first.status().playing);
    drop(second);
    first.play();
    until("the first one to end", || first.status().ended);
}

fn dropping_never_waits_for_the_main_thread() {
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    let player = Player::open(&fixture("h264_aac.mp4"), SILENT, true, wake.clone());
    ready(&player);
    let (entered, left) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (enter, leave) = (entered.clone(), left.clone());
    DispatchQueue::main().exec_async(move || {
        enter.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_secs(3));
        leave.store(true, Ordering::SeqCst);
    });
    until("the main thread to be busy", || entered.load(Ordering::SeqCst));
    player.seek(Duration::from_millis(500));
    player.pause();
    drop(player);
    until("the thread to exit", || Arc::strong_count(&wake) == 1);
    assert!(!left.load(Ordering::SeqCst), "waited for the main thread");
}
