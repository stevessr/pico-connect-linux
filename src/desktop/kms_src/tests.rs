use std::os::fd::{FromRawFd, OwnedFd};

use super::gl::{PrimaryImageCache, PrimaryKey, ValidatedTargetCache};
use super::gl_api::DRM_FORMAT_MOD_LINEAR;
use super::helper::FrameFds;

fn key(id: u32, ext: bool) -> PrimaryKey {
    PrimaryKey {
        fb_id: id,
        inode: u64::from(id) + 100,
        width: 1920,
        height: 1080,
        fourcc: 0x3432_5258,
        pitch: 7680,
        offset: 0,
        modifier: if ext { DRM_FORMAT_MOD_LINEAR } else { 1 },
        external: ext,
    }
}

#[test]
fn primary_image_cache_reuses_and_evicts_lru() {
    let mut cache = PrimaryImageCache::new(4);
    for i in 1..=4 {
        assert!(cache.insert(key(i, false), i).is_none());
    }
    assert_eq!(cache.get(key(1, false)), Some(1));
    assert_eq!(cache.insert(key(5, false), 5), Some(2));
    assert!(cache.get(key(2, false)).is_none());
    assert_eq!(cache.get(key(1, false)), Some(1));
    assert_eq!(cache.get(key(1, true)), None);
    assert_eq!(cache.drain().len(), 4);
}

#[test]
fn validated_target_cache_tracks_dimensions_and_bounds_capacity() {
    let mut cache = ValidatedTargetCache::new(3);
    assert!(!cache.contains(10, 1920, 1080));
    cache.insert(10, 1920, 1080);
    assert!(cache.contains(10, 1920, 1080));
    // Resized texture with the same GL ID must re-validate and replace the old entry.
    assert!(!cache.contains(10, 2560, 1440));
    cache.insert(10, 2560, 1440);
    assert!(cache.contains(10, 2560, 1440));
    assert!(!cache.contains(10, 1920, 1080));

    cache.insert(11, 2560, 1440);
    cache.insert(12, 2560, 1440);
    cache.insert(13, 2560, 1440);
    assert!(!cache.contains(10, 2560, 1440));
    assert!(cache.contains(11, 2560, 1440));
    assert!(cache.contains(12, 2560, 1440));
    assert!(cache.contains(13, 2560, 1440));
}

#[test]
fn frame_fds_stores_up_to_two_on_stack_and_drops_overflow() {
    let make_fd = || {
        let fd = unsafe { libc::memfd_create(c"pico-kms-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        unsafe { OwnedFd::from_raw_fd(fd) }
    };
    let mut fds = FrameFds::new();
    assert_eq!(fds.len(), 0);
    assert!(fds.push(make_fd()));
    assert!(fds.push(make_fd()));
    assert!(!fds.push(make_fd()));
    assert_eq!(fds.len(), 2);
    assert_eq!(fds.iter().count(), 2);
}
