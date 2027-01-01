// SPDX-License-Identifier: GPL-3.0-or-later
//! Images between two real cores on loopback: a 20 MiB image arrives byte for byte, a peer
//! without images is left alone, and text does not wait for an image.

#![allow(clippy::print_stdout)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use nibble_core::{DEFAULT_MAX_IMAGE_BYTES, DeviceKind, ImageFormat, SubmitResult, Via};
use nibble_testkit::harness::{Net, WAIT, pair, without_udp};

const LEN: usize = DEFAULT_MAX_IMAGE_BYTES as usize;

fn png(len: usize, salt: u8) -> Arc<[u8]> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.extend((v.len()..len).map(|i| (i % 251) as u8 ^ salt));
    v.into()
}

/// A paired PC and phone that both sync images.
fn net() -> Net {
    prepared(Net::new(&[DeviceKind::Desktop, DeviceKind::Phone]))
}

fn prepared(net: Net) -> Net {
    for p in &net.peers {
        p.core().set_max_image_bytes(DEFAULT_MAX_IMAGE_BYTES);
    }
    pair(&net.peers[0], &net.peers[1]);
    net
}

#[test]
fn a_20_mib_image_arrives_intact_in_both_directions() {
    image_both_ways(&net());
}

#[test]
fn a_20_mib_image_arrives_intact_over_tcp() {
    let kinds = [DeviceKind::Desktop, DeviceKind::Phone];
    let net = prepared(Net::with(&kinds, |_, cfg| without_udp(cfg)));
    image_both_ways(&net);
    let d = net.peers[0].core().diagnostics();
    assert_eq!(d.sessions[0].via, Via::Tcp);
}

fn image_both_ways(net: &Net) {
    let (a, b) = (&net.peers[0], &net.peers[1]);
    for (from, to, salt) in [(a, b, 1), (b, a, 2)] {
        let data = png(LEN, salt);
        let t = Instant::now();
        assert_eq!(
            from.copy_image(ImageFormat::Png, data.clone()),
            SubmitResult::Queued
        );
        let w = to.wait_image(&data);
        println!("20 MiB image arrived after {:?}", t.elapsed());
        assert_eq!(w.from, from.id());
        assert_eq!(from.counters(to.id()).pulls_served, 1);
    }
}

#[test]
fn a_peer_with_images_off_gets_text_only() {
    let net = net();
    let (a, b) = (&net.peers[0], &net.peers[1]);
    b.core().set_max_image_bytes(0);
    // Behind the capability update on the same stream, so `a` has it once this is here.
    b.copy("ready");
    a.wait_clipboard("ready");
    a.copy_image(ImageFormat::Png, png(1000, 3));
    a.copy("after");
    b.wait_clipboard("after");
    assert_eq!(b.write_count(), 1);
    assert_eq!(a.counters(b.id()).pulls_served, 0);
}

#[test]
fn text_does_not_wait_for_an_image() {
    let net = net();
    let (a, b) = (&net.peers[0], &net.peers[1]);
    let mut idle = Vec::new();
    for i in 0..5 {
        let text = format!("idle {i}");
        let t = Instant::now();
        b.copy(&text);
        a.wait_clipboard(&text);
        idle.push(t.elapsed());
    }
    let mut busy = Vec::new();
    for i in 0..5 {
        let data = png(LEN, 10 + i);
        let text = format!("busy {i}");
        a.copy_image(ImageFormat::Png, data);
        // Copy the text only once the image moves: copied before the image has its time stamp,
        // it would be the older of the two and rightly lose.
        let deadline = Instant::now() + WAIT;
        while a.counters(b.id()).pulls_served <= u64::from(i) {
            assert!(Instant::now() < deadline, "the image was not asked for");
            std::thread::sleep(Duration::from_millis(1));
        }
        let t = Instant::now();
        b.copy(&text);
        a.wait_clipboard(&text);
        busy.push(t.elapsed());
    }
    idle.sort();
    busy.sort();
    println!(
        "text delay: median {:?} (max {:?}) idle, {:?} (max {:?}) while a 20 MiB image moves",
        idle[2], idle[4], busy[2], busy[4]
    );
    // Far below the time a stuck control stream would take.
    assert!(busy[4].as_secs() < 3, "{busy:?}");
}

#[test]
fn the_last_of_many_quick_images_arrives() {
    let net = net();
    let (a, b) = (&net.peers[0], &net.peers[1]);
    for round in 0..12 {
        let images: Vec<_> = (0..8).map(|i| png(300 + i, round)).collect();
        for data in &images {
            a.copy_image(ImageFormat::Png, data.clone());
        }
        // At times more requests than may be outstanding: one is refused, and offered again.
        b.wait_image(&images[7]);
        // The offer rate recovers.
        std::thread::sleep(Duration::from_millis(500));
    }
}
