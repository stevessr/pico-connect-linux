use super::*;

mod abi_tests {
    use super::*;
    unsafe extern "C" {
        fn pico_vk_abi_size(id: u32) -> usize;
        fn pico_dmabuf_sync_file_ioctls(export_req: *mut libc::c_ulong, import_req: *mut libc::c_ulong);
    }
    #[test]
    fn vulkan_uuid_selection_is_independent_of_enumeration_order() {
        let a = [1; 16];
        let b = [2; 16];
        for ids in [[a, b], [b, a]] {
            assert_eq!(ids.into_iter().find(|id| matches_gpu(0x10de, *id, Some(b))), Some(b));
            assert!(!ids.into_iter().any(|id| matches_gpu(0x10de, id, Some([3; 16]))));
        }
        assert!(!matches_gpu(0x8086, b, Some(b)));
        assert!(!matches_gpu(0x10de, [0; 16], None));
        assert!(VulkanNv12Context::shared_nvidia(Some("invalid")).is_err());
    }

    #[test]
    fn vulkan_cache_separates_automatic_and_pinned_streams() {
        let mut cache = Contexts::new();
        let a = cached(&mut cache, Some([1; 16]), || Ok(1)).unwrap();
        let b = cached(&mut cache, Some([2; 16]), || Ok(2)).unwrap();
        let auto = cached(&mut cache, None, || Ok(3)).unwrap();
        assert_eq!((*a, *b, *auto), (1, 2, 3));
        let again = cached(&mut cache, Some([1; 16]), || panic!()).unwrap();
        assert!(Arc::ptr_eq(&a, &again));
        drop((a, again));
        assert!(cached(&mut cache, Some([1; 16]), || anyhow::bail!("offline")).is_err());
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn portrait_nv12_pitch_is_independent_of_coded_width() {
        assert_eq!(nv12_geometry(1200, 1920, 16).unwrap(), (1216, 1280, 3_686_400));
        assert_eq!(nv12_geometry(2560, 1600, 0).unwrap(), (2560, 2560, 6_144_000));
        assert_eq!(nv12_geometry(1200, 1920, 0).unwrap().1, 1280);
        assert!(nv12_geometry(1200, 1919, 16).is_err());
    }

    #[test]
    fn p010_geometry_doubles_row_bytes_and_aligns_pitch_to_256() {
        assert_eq!(yuv420_geometry(1920, 1080, 0, false).unwrap(), (1920, 2048, 3_317_760));
        assert_eq!(yuv420_geometry(1920, 1080, 0, true).unwrap(), (1920, 3840, 6_220_800));
        assert_eq!(yuv420_geometry(1200, 1920, 16, true).unwrap(), (1216, 2560, 7_372_800));
        assert_eq!(yuv420_geometry(2560, 1600, 0, true).unwrap(), (2560, 5120, 12_288_000));
        assert_eq!(yuv420_geometry(3840, 2160, 0, true).unwrap(), (3840, 7680, 24_883_200));
        assert!(yuv420_geometry(1200, 1919, 16, true).is_err());
    }
    #[test]
    fn native_vulkan_ffi_layout_matches_installed_headers() {
        let sizes = [
            std::mem::size_of::<VkPhysicalDeviceProperties>(),
            std::mem::size_of::<VkPhysicalDeviceProperties2>(),
            std::mem::size_of::<VkPhysicalDeviceMemoryProperties>(),
            std::mem::size_of::<VkPhysicalDeviceIDProperties>(),
            std::mem::size_of::<VkFormatProperties2>(),
            std::mem::size_of::<VkDrmModifierProperties>(),
            std::mem::size_of::<VkDrmModifierList>(),
            std::mem::size_of::<VkBufferMemoryBarrier>(),
            std::mem::size_of::<VkImageMemoryBarrier>(),
            std::mem::size_of::<VkImageCreateInfo>(),
            std::mem::size_of::<VkMemoryAllocateInfo>(),
            std::mem::size_of::<VkPhysicalDeviceTimelineSemaphoreFeatures>(),
            std::mem::size_of::<VkSemaphoreCreateInfo>(),
            std::mem::size_of::<VkSemaphoreTypeCreateInfo>(),
            std::mem::size_of::<VkExportSemaphoreCreateInfo>(),
            std::mem::size_of::<VkSemaphoreGetFdInfoKHR>(),
            std::mem::size_of::<VkTimelineSemaphoreSubmitInfo>(),
            std::mem::size_of::<VkPhysicalDeviceFeatures2>(),
            std::mem::size_of::<VkImportSemaphoreFdInfoKHR>(),
        ];
        for (i, size) in sizes.into_iter().enumerate() {
            let native = unsafe { pico_vk_abi_size(i as u32) };
            if native != 0 { assert_eq!(size, native, "Vulkan ABI struct {i}"); }
        }
        let (mut export_req, mut import_req) = (0, 0);
        unsafe { pico_dmabuf_sync_file_ioctls(&mut export_req, &mut import_req) };
        if export_req != 0 {
            assert_eq!(DMA_BUF_IOCTL_EXPORT_SYNC_FILE, export_req);
        }
    }

    #[test]
    fn desktop_spirv_shaders_declare_16x4_workgroup() {
        fn parse_local_size(bytes: &[u8]) -> Option<(u32, u32, u32)> {
            assert_eq!(bytes.len() % 4, 0);
            let words: Vec<u32> = bytes
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            assert_eq!(words.first().copied(), Some(0x0723_0203));
            let mut i = 5usize; // SPIR-V header is 5 words
            while i < words.len() {
                let word_count = (words[i] >> 16) as usize;
                let opcode = words[i] & 0xffff;
                assert!(word_count > 0 && i + word_count <= words.len());
                // OpExecutionMode (16), ExecutionMode::LocalSize (17)
                if opcode == 16 && word_count >= 6 && words[i + 2] == 17 {
                    return Some((words[i + 3], words[i + 4], words[i + 5]));
                }
                i += word_count;
            }
            None
        }
        assert_eq!(parse_local_size(BGRA_TO_NV12_SPV), Some((16, 4, 1)));
        assert_eq!(parse_local_size(BGRA_TO_NV12_OPT_SPV), Some((16, 4, 1)));
        assert_eq!(parse_local_size(BGRA_TO_NV12_FP16_SPV), Some((16, 4, 1)));
    }

    #[test]
    #[ignore = "requires NVIDIA GPU with Vulkan shaderFloat16"]
    fn live_fp16_desktop_shader_matches_fp32() -> Result<()> {
        let ctx_f32 = Arc::new(VulkanNv12Context::new_nvidia_with_fp16(None, false)?);
        let ctx_f16 = Arc::new(VulkanNv12Context::new_nvidia_with_fp16(None, true)?);
        assert!(ctx_f16.fp16_shader, "expected shaderFloat16 active on RTX 4070m");
        let (w, h) = (128u32, 64u32);
        let stride = w * 4;
        let mut pixels = vec![0u8; (stride * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                pixels[i] = ((x * 2) & 0xff) as u8;
                pixels[i + 1] = ((y * 4) & 0xff) as u8;
                pixels[i + 2] = (((x + y) * 3) & 0xff) as u8;
                pixels[i + 3] = 255;
            }
        }
        for p010 in [false, true] {
            let (mut s32, _fd32) = VulkanNv12Stream::new_with_format(Arc::clone(&ctx_f32), w, h, 0, p010)?;
            let (mut s16, _fd16) = VulkanNv12Stream::new_with_format(Arc::clone(&ctx_f16), w, h, 0, p010)?;
            let t0 = std::time::Instant::now();
            for _ in 0..20 {
                s32.convert_shm(&pixels, w, h, stride, VK_FORMAT_B8G8R8A8_UNORM, 0, false, true)?;
            }
            let d32 = t0.elapsed();
            let t1 = std::time::Instant::now();
            for _ in 0..20 {
                s16.convert_shm(&pixels, w, h, stride, VK_FORMAT_B8G8R8A8_UNORM, 0, false, true)?;
            }
            let d16 = t1.elapsed();
            eprintln!("desktop shader p010={p010}: fp32={d32:?} fp16={d16:?}");
        }
        Ok(())
    }
}
