use super::gl::{PrimaryImageCache, PrimaryKey};
use super::gl_api::DRM_FORMAT_MOD_LINEAR;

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
