//! Cached Android `AHardwareBuffer` -> Vulkan image / sampler importer.
//!
//! MediaCodec `ImageFormat::PRIVATE` buffers have `format == VK_FORMAT_UNDEFINED` and a non-zero
//! `externalFormat` (`VkExternalFormatANDROID`), which require an immutable
//! `VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER` with `VkSamplerYcbcrConversion`.
//! PyroWave 4:4:4 foveal inset buffers have standard `VK_FORMAT_R8G8B8A8_UNORM` and bind through a
//! normal `COMBINED_IMAGE_SAMPLER`.
//!
//! Android `BufferQueue` and PyroWave reuse a small fixed pool (~10–11) of `AHardwareBuffer`s, so
//! caching by pointer (while holding an `AHardwareBuffer_acquire` reference so the address cannot
//! be recycled to a different object while cached) achieves ~100% cache hit rate in steady state
//! with zero per-frame image/memory allocation churn.

use crate::vk_util::VulkanCore;
use ash::vk::{self, Handle as _};
use balvr_common::glam::{UVec2, Vec2};
use std::{collections::HashMap, ffi::c_void, sync::Arc};

#[cfg(target_os = "android")]
const MAX_CACHE_ENTRIES: usize = 128;

/// Key identifying a distinct immutable-sampler descriptor-set layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) enum AhbLayoutKey {
    /// Standard RGBA/non-external image sampled with LINEAR or NEAREST filter.
    Standard { nearest: bool },
    /// External YUV image with `VkSamplerYcbcrConversion` for a specific `external_format` and
    /// range mode (`fix_limited_range`: true -> BT.709 full range; false -> suggested/narrow).
    ExternalYuv {
        external_format: u64,
        fix_limited_range: bool,
    },
}

pub(crate) struct AhbSamplerProfile {
    pub conversion: vk::SamplerYcbcrConversion,
    pub sampler: vk::Sampler,
    pub set_layout: vk::DescriptorSetLayout,
}

pub(crate) struct ImportedAhb {
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub buffer_ptr: usize,
    pub size: UVec2,
    pub image: vk::Image,
    pub memory: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub descriptor_set: vk::DescriptorSet,
    pub desc_pool: vk::DescriptorPool,
    pub layout_key: AhbLayoutKey,
    pub set_layout: vk::DescriptorSetLayout,
    /// Current Vulkan image layout (`UNDEFINED` before first barrier, then `sample_layout`).
    pub current_layout: vk::ImageLayout,
    /// Target layout expected by the descriptor set (`SHADER_READ_ONLY_OPTIMAL` for external YUV,
    /// `GENERAL` for PyroWave RGBA AHB).
    pub sample_layout: vk::ImageLayout,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub last_used: u64,
}

impl ImportedAhb {
    pub fn is_external_yuv(&self) -> bool {
        matches!(self.layout_key, AhbLayoutKey::ExternalYuv { .. })
    }

    /// Advances `current_layout` to `sample_layout` and returns `(old_layout, new_layout)`
    /// for a Vulkan image memory barrier.
    pub fn take_sample_barrier_layouts(&mut self) -> (vk::ImageLayout, vk::ImageLayout) {
        let old = self.current_layout;
        self.current_layout = self.sample_layout;
        (old, self.sample_layout)
    }
}

/// Color-space / range provenance of an imported frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImportColorSpace {
    /// Standard AHB RGBA/RGB texture (may require limited-range expansion if configured).
    StandardAhb,
    /// External YUV AHB with hardware `VkSamplerYcbcrConversion` (range handled by sampler).
    ExternalYuvAhb,
    /// Same-device native Vulkan RGBA image produced by PyroWave (already full-range).
    NativeFullRangeVk,
}

impl ImportColorSpace {
    pub fn needs_limited_range_fix(self) -> bool {
        matches!(self, Self::StandardAhb)
    }
}

/// Snapshot of an imported AHB or native Vulkan image ready for shader sampling in a frame.
#[derive(Clone, Copy)]
pub(crate) struct PreparedImport {
    pub image: vk::Image,
    pub descriptor_set: vk::DescriptorSet,
    pub layout_key: AhbLayoutKey,
    pub set_layout: vk::DescriptorSetLayout,
    pub color_space: ImportColorSpace,
    pub old_layout: vk::ImageLayout,
    pub new_layout: vk::ImageLayout,
    pub scale: Vec2,
}

impl PreparedImport {
    pub fn from_ahb(imported: &mut ImportedAhb, scale: Vec2) -> Self {
        let (old_layout, new_layout) = imported.take_sample_barrier_layouts();
        Self {
            image: imported.image,
            descriptor_set: imported.descriptor_set,
            layout_key: imported.layout_key,
            set_layout: imported.set_layout,
            color_space: if imported.is_external_yuv() {
                ImportColorSpace::ExternalYuvAhb
            } else {
                ImportColorSpace::StandardAhb
            },
            old_layout,
            new_layout,
            scale,
        }
    }

    pub fn from_native_vk(
        image: vk::Image,
        descriptor_set: vk::DescriptorSet,
        layout_key: AhbLayoutKey,
        set_layout: vk::DescriptorSetLayout,
        scale: Vec2,
    ) -> Self {
        Self {
            image,
            descriptor_set,
            layout_key,
            set_layout,
            color_space: ImportColorSpace::NativeFullRangeVk,
            old_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            new_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            scale,
        }
    }

    pub fn to_shader_read_barrier(self) -> vk::ImageMemoryBarrier<'static> {
        vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::SHADER_READ)
            .old_layout(self.old_layout)
            .new_layout(self.new_layout)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(self.image)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    buffer_ptr: usize,
    fix_limited_range: bool,
    nearest: bool,
}

pub(crate) struct AhbImportCache {
    core: Arc<VulkanCore>,
    #[cfg(target_os = "android")]
    ahb_fn: Option<ash::android::external_memory_android_hardware_buffer::Device>,
    profiles: HashMap<AhbLayoutKey, AhbSamplerProfile>,
    /// SoA cache (~10-12 steady-state entries): parallel dense keys avoid hashing and double lookups.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    entry_keys: Vec<CacheKey>,
    entries: Vec<ImportedAhb>,
    /// Cached descriptor sets for same-device native `VkImageView`s (e.g. PyroWave shared device).
    /// The caller owns the `VkImage`/`VkImageView`; this cache only owns the descriptor pools.
    native_entries: HashMap<(u64, bool), (vk::DescriptorPool, vk::DescriptorSet)>,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    use_counter: u64,
}

impl AhbImportCache {
    pub fn new(core: Arc<VulkanCore>) -> Self {
        #[cfg(target_os = "android")]
        let ahb_fn = core.supports_ahb.then(|| {
            ash::android::external_memory_android_hardware_buffer::Device::new(
                &core.instance,
                &core.device,
            )
        });
        Self {
            core,
            #[cfg(target_os = "android")]
            ahb_fn,
            profiles: HashMap::new(),
            entry_keys: Vec::with_capacity(16),
            entries: Vec::with_capacity(16),
            native_entries: HashMap::new(),
            use_counter: 0,
        }
    }

    /// Ensures the standard (non-YCbCr) immutable-sampler layout exists and returns it.
    pub fn ensure_standard_profile(&mut self, nearest: bool) -> &AhbSamplerProfile {
        let key = AhbLayoutKey::Standard { nearest };
        if !self.profiles.contains_key(&key) {
            let filter = if nearest {
                vk::Filter::NEAREST
            } else {
                vk::Filter::LINEAR
            };
            let sampler = unsafe {
                self.core
                    .device
                    .create_sampler(
                        &vk::SamplerCreateInfo::default()
                            .mag_filter(filter)
                            .min_filter(filter)
                            .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                            .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                            .max_lod(0.0),
                        None,
                    )
                    .expect("vkCreateSampler (AHB standard) failed")
            };
            let immutable = [sampler];
            let bindings = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)
                .immutable_samplers(&immutable)];
            let set_layout = unsafe {
                self.core
                    .device
                    .create_descriptor_set_layout(
                        &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                        None,
                    )
                    .expect("vkCreateDescriptorSetLayout (AHB standard) failed")
            };
            self.profiles.insert(
                key,
                AhbSamplerProfile {
                    conversion: vk::SamplerYcbcrConversion::null(),
                    sampler,
                    set_layout,
                },
            );
        }
        self.profiles.get(&key).unwrap()
    }

    /// Imports (or returns cached) `AHardwareBuffer` as a Vulkan image + descriptor set.
    /// Returns `None` if `buffer` is null, off-Android, or import fails.
    ///
    /// # Safety
    /// `buffer` must be null or a valid `AHardwareBuffer*`.
    pub unsafe fn import(
        &mut self,
        buffer: *const c_void,
        fix_limited_range: bool,
        nearest: bool,
    ) -> Option<&mut ImportedAhb> {
        #[cfg(not(target_os = "android"))]
        {
            let _ = (buffer, fix_limited_range, nearest);
            None
        }

        #[cfg(target_os = "android")]
        {
            if buffer.is_null() {
                return None;
            }
            let ahb_fn = self.ahb_fn.as_ref()?;
            let key = CacheKey {
                buffer_ptr: buffer as usize,
                fix_limited_range,
                nearest,
            };
            self.use_counter += 1;
            let tick = self.use_counter;

            if let Some(idx) = self.entry_keys.iter().position(|k| *k == key) {
                let entry = &mut self.entries[idx];
                entry.last_used = tick;
                return Some(entry);
            }

            // Evict oldest entry when cache is full (wait device idle first so no in-flight cmd
            // buffer references the evicted VkImage/VkDeviceMemory).
            if self.entries.len() >= MAX_CACHE_ENTRIES
                && let Some((oldest_idx, _)) = self
                    .entries
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, entry)| entry.last_used)
            {
                self.core.wait_idle();
                self.entry_keys.swap_remove(oldest_idx);
                let old = self.entries.swap_remove(oldest_idx);
                self.destroy_entry(old);
            }

            let Some(size) = (unsafe { crate::hardware_buffer_size(buffer) }) else {
                balvr_common::warn!("AHardwareBuffer_describe returned empty size");
                return None;
            };

            let mut format_props = vk::AndroidHardwareBufferFormatPropertiesANDROID::default();
            let (allocation_size, memory_type_bits) = {
                let mut ahb_props = vk::AndroidHardwareBufferPropertiesANDROID::default()
                    .push_next(&mut format_props);
                if let Err(err) = unsafe {
                    ahb_fn.get_android_hardware_buffer_properties(
                        buffer as *const vk::AHardwareBuffer,
                        &mut ahb_props,
                    )
                } {
                    balvr_common::warn!(
                        "vkGetAndroidHardwareBufferPropertiesANDROID failed: {err:?}"
                    );
                    return None;
                }
                (ahb_props.allocation_size, ahb_props.memory_type_bits)
            };

            let is_external_yuv =
                format_props.format == vk::Format::UNDEFINED && format_props.external_format != 0;

            let (layout_key, conversion, set_layout) = if is_external_yuv {
                let lkey = AhbLayoutKey::ExternalYuv {
                    external_format: format_props.external_format,
                    fix_limited_range,
                };
                if !self.profiles.contains_key(&lkey) {
                    let profile = self.create_ycbcr_profile(&format_props, fix_limited_range)?;
                    self.profiles.insert(lkey, profile);
                }
                let p = self.profiles.get(&lkey).unwrap();
                (lkey, p.conversion, p.set_layout)
            } else {
                let p = self.ensure_standard_profile(nearest);
                (
                    AhbLayoutKey::Standard { nearest },
                    vk::SamplerYcbcrConversion::null(),
                    p.set_layout,
                )
            };

            let mut ext_mem_info = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::ANDROID_HARDWARE_BUFFER_ANDROID);
            let mut ext_fmt_info =
                vk::ExternalFormatANDROID::default().external_format(if is_external_yuv {
                    format_props.external_format
                } else {
                    0
                });
            let mut img_info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(if is_external_yuv {
                    vk::Format::UNDEFINED
                } else {
                    format_props.format
                })
                .extent(vk::Extent3D {
                    width: size.x,
                    height: size.y,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::SAMPLED)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut ext_mem_info);
            if is_external_yuv {
                img_info = img_info.push_next(&mut ext_fmt_info);
            }

            let image = match unsafe { self.core.device.create_image(&img_info, None) } {
                Ok(img) => img,
                Err(err) => {
                    balvr_common::warn!("vkCreateImage (AHB) failed: {err:?}");
                    return None;
                }
            };

            let Some(mem_type) = self
                .core
                .find_memory_type(memory_type_bits, vk::MemoryPropertyFlags::empty())
            else {
                balvr_common::warn!("No valid memory type for AHardwareBuffer");
                unsafe { self.core.device.destroy_image(image, None) };
                return None;
            };

            let mut import_info = vk::ImportAndroidHardwareBufferInfoANDROID::default()
                .buffer(buffer as *mut vk::AHardwareBuffer);
            let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let alloc_info = vk::MemoryAllocateInfo::default()
                .allocation_size(allocation_size)
                .memory_type_index(mem_type)
                .push_next(&mut import_info)
                .push_next(&mut dedicated_info);
            let memory = match unsafe { self.core.device.allocate_memory(&alloc_info, None) } {
                Ok(mem) => mem,
                Err(err) => {
                    balvr_common::warn!("vkAllocateMemory (AHB) failed: {err:?}");
                    unsafe { self.core.device.destroy_image(image, None) };
                    return None;
                }
            };

            if let Err(err) = unsafe { self.core.device.bind_image_memory(image, memory, 0) } {
                balvr_common::warn!("vkBindImageMemory (AHB) failed: {err:?}");
                unsafe {
                    self.core.device.free_memory(memory, None);
                    self.core.device.destroy_image(image, None);
                }
                return None;
            }

            let mut ycbcr_view_info =
                vk::SamplerYcbcrConversionInfo::default().conversion(conversion);
            let mut view_info = vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(if is_external_yuv {
                    vk::Format::UNDEFINED
                } else {
                    format_props.format
                })
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            if is_external_yuv {
                view_info = view_info.push_next(&mut ycbcr_view_info);
            }
            let view = match unsafe { self.core.device.create_image_view(&view_info, None) } {
                Ok(v) => v,
                Err(err) => {
                    balvr_common::warn!("vkCreateImageView (AHB) failed: {err:?}");
                    unsafe {
                        self.core.device.free_memory(memory, None);
                        self.core.device.destroy_image(image, None);
                    }
                    return None;
                }
            };

            let pool_sizes = [vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: 1,
            }];
            let desc_pool = unsafe {
                self.core
                    .device
                    .create_descriptor_pool(
                        &vk::DescriptorPoolCreateInfo::default()
                            .max_sets(1)
                            .pool_sizes(&pool_sizes),
                        None,
                    )
                    .expect("vkCreateDescriptorPool (AHB) failed")
            };
            let layouts = [set_layout];
            let descriptor_set = unsafe {
                self.core
                    .device
                    .allocate_descriptor_sets(
                        &vk::DescriptorSetAllocateInfo::default()
                            .descriptor_pool(desc_pool)
                            .set_layouts(&layouts),
                    )
                    .expect("vkAllocateDescriptorSets (AHB) failed")[0]
            };

            let image_layout = if is_external_yuv {
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
            } else {
                // PyroWave outputs in VK_IMAGE_LAYOUT_GENERAL.
                vk::ImageLayout::GENERAL
            };
            let img_desc = [vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(image_layout)];
            let write = [vk::WriteDescriptorSet::default()
                .dst_set(descriptor_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&img_desc)];
            unsafe { self.core.device.update_descriptor_sets(&write, &[]) };

            // Hold an AHB reference while cached so the pointer cannot be recycled to another
            // buffer while this VkImage/VkDeviceMemory is alive.
            unsafe { android_ahb_acquire(buffer) };

            self.entry_keys.push(key);
            self.entries.push(ImportedAhb {
                buffer_ptr: buffer as usize,
                size,
                image,
                memory,
                view,
                descriptor_set,
                desc_pool,
                layout_key,
                set_layout,
                current_layout: vk::ImageLayout::UNDEFINED,
                sample_layout: image_layout,
                last_used: tick,
            });
            self.entries.last_mut()
        }
    }

    #[cfg(target_os = "android")]
    fn create_ycbcr_profile(
        &self,
        format_props: &vk::AndroidHardwareBufferFormatPropertiesANDROID<'_>,
        fix_limited_range: bool,
    ) -> Option<AhbSamplerProfile> {
        if !self.core.supports_ycbcr_conversion {
            balvr_common::error!(
                "Device lacks samplerYcbcrConversion for external AHardwareBuffer"
            );
            return None;
        }
        let chroma_filter = if format_props
            .format_features
            .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE_YCBCR_CONVERSION_LINEAR_FILTER)
        {
            vk::Filter::LINEAR
        } else {
            vk::Filter::NEAREST
        };

        // When fix_limited_range is enabled, the stream is full-range BT.709 YCbCr. Request exact
        // hardware YCBCR_709 + ITU_FULL conversion; otherwise use the driver's suggested model/range.
        let (ycbcr_model, ycbcr_range) = if fix_limited_range {
            (
                vk::SamplerYcbcrModelConversion::YCBCR_709,
                vk::SamplerYcbcrRange::ITU_FULL,
            )
        } else {
            (
                format_props.suggested_ycbcr_model,
                format_props.suggested_ycbcr_range,
            )
        };

        let mut ext_fmt =
            vk::ExternalFormatANDROID::default().external_format(format_props.external_format);
        // Vulkan spec: when externalFormat != 0, components must be IDENTITY (or match suggested).
        let conv_info = vk::SamplerYcbcrConversionCreateInfo::default()
            .format(vk::Format::UNDEFINED)
            .ycbcr_model(ycbcr_model)
            .ycbcr_range(ycbcr_range)
            .components(vk::ComponentMapping::default())
            .x_chroma_offset(format_props.suggested_x_chroma_offset)
            .y_chroma_offset(format_props.suggested_y_chroma_offset)
            .chroma_filter(chroma_filter)
            .force_explicit_reconstruction(false)
            .push_next(&mut ext_fmt);

        let conversion = match unsafe {
            self.core
                .device
                .create_sampler_ycbcr_conversion(&conv_info, None)
        } {
            Ok(c) => c,
            Err(err) => {
                balvr_common::warn!("vkCreateSamplerYcbcrConversion failed: {err:?}");
                return None;
            }
        };

        let mut sampler_ycbcr = vk::SamplerYcbcrConversionInfo::default().conversion(conversion);
        let sampler_info = vk::SamplerCreateInfo::default()
            .mag_filter(chroma_filter)
            .min_filter(chroma_filter)
            .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .min_lod(0.0)
            .max_lod(0.0)
            .anisotropy_enable(false)
            .unnormalized_coordinates(false)
            .push_next(&mut sampler_ycbcr);
        let sampler = match unsafe { self.core.device.create_sampler(&sampler_info, None) } {
            Ok(s) => s,
            Err(err) => {
                balvr_common::warn!("vkCreateSampler (YCbCr) failed: {err:?}");
                unsafe {
                    self.core
                        .device
                        .destroy_sampler_ycbcr_conversion(conversion, None);
                }
                return None;
            }
        };

        let immutable = [sampler];
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)
            .immutable_samplers(&immutable)];
        let set_layout = unsafe {
            self.core
                .device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .expect("vkCreateDescriptorSetLayout (YCbCr) failed")
        };

        balvr_common::info!(
            "Created Vulkan YCbCr sampler profile for external_format={:#x} \
             (model={:?}, range={:?}, chroma_filter={:?})",
            format_props.external_format,
            ycbcr_model,
            ycbcr_range,
            chroma_filter
        );

        Some(AhbSamplerProfile {
            conversion,
            sampler,
            set_layout,
        })
    }

    /// Caches a descriptor set for a same-device native `VkImageView` (in
    /// `SHADER_READ_ONLY_OPTIMAL`, standard RGBA format) without importing an `AHardwareBuffer`.
    pub fn import_native_vk(
        &mut self,
        view: vk::ImageView,
        nearest: bool,
    ) -> (vk::DescriptorSet, AhbLayoutKey, vk::DescriptorSetLayout) {
        let layout_key = AhbLayoutKey::Standard { nearest };
        let set_layout = self.ensure_standard_profile(nearest).set_layout;
        let key = (view.as_raw(), nearest);
        if let Some(&(_, desc_set)) = self.native_entries.get(&key) {
            return (desc_set, layout_key, set_layout);
        }
        let device = &self.core.device;
        let pool_sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: 1,
        }];
        let desc_pool = unsafe {
            device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(1)
                        .pool_sizes(&pool_sizes),
                    None,
                )
                .expect("vkCreateDescriptorPool (native VkImage) failed")
        };
        let layouts = [set_layout];
        let desc_set = unsafe {
            device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(desc_pool)
                        .set_layouts(&layouts),
                )
                .expect("vkAllocateDescriptorSets (native VkImage) failed")[0]
        };
        let img_info = [vk::DescriptorImageInfo {
            sampler: vk::Sampler::null(), // immutable sampler in layout
            image_view: view,
            image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        }];
        let writes = [vk::WriteDescriptorSet::default()
            .dst_set(desc_set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&img_info)];
        unsafe {
            device.update_descriptor_sets(&writes, &[]);
        }
        self.native_entries.insert(key, (desc_pool, desc_set));
        (desc_set, layout_key, set_layout)
    }

    /// Drops all cached AHardwareBuffer imports and native VkImage descriptor sets (keeping
    /// sampler profiles alive). Must only be called after ensuring GPU work referencing them has
    /// completed.
    pub fn clear_entries(&mut self) {
        if self.entries.is_empty() && self.native_entries.is_empty() {
            return;
        }
        self.core.wait_idle();
        self.entry_keys.clear();
        let drained: Vec<_> = self.entries.drain(..).collect();
        for entry in drained {
            self.destroy_entry(entry);
        }
        for (_, (desc_pool, _)) in self.native_entries.drain() {
            unsafe {
                self.core.device.destroy_descriptor_pool(desc_pool, None);
            }
        }
    }

    fn destroy_entry(&self, entry: ImportedAhb) {
        unsafe {
            self.core
                .device
                .destroy_descriptor_pool(entry.desc_pool, None);
            self.core.device.destroy_image_view(entry.view, None);
            self.core.device.destroy_image(entry.image, None);
            self.core.device.free_memory(entry.memory, None);
            #[cfg(target_os = "android")]
            android_ahb_release(entry.buffer_ptr as *const c_void);
        }
    }
}

impl Drop for AhbImportCache {
    fn drop(&mut self) {
        self.clear_entries();
        unsafe {
            for (_, profile) in self.profiles.drain() {
                self.core
                    .device
                    .destroy_descriptor_set_layout(profile.set_layout, None);
                self.core.device.destroy_sampler(profile.sampler, None);
                if profile.conversion != vk::SamplerYcbcrConversion::null() {
                    self.core
                        .device
                        .destroy_sampler_ycbcr_conversion(profile.conversion, None);
                }
            }
        }
    }
}

#[cfg(target_os = "android")]
#[link(name = "android")]
unsafe extern "C" {
    fn AHardwareBuffer_acquire(buffer: *const c_void);
    fn AHardwareBuffer_release(buffer: *const c_void);
}

#[cfg(target_os = "android")]
unsafe fn android_ahb_acquire(buffer: *const c_void) {
    unsafe { AHardwareBuffer_acquire(buffer) };
}

#[cfg(target_os = "android")]
unsafe fn android_ahb_release(buffer: *const c_void) {
    unsafe { AHardwareBuffer_release(buffer) };
}
