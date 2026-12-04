#pragma once
#include "RgbToNv12.h"
#include "VideoEncoder.h"
#include "balvr_server/CenterRoiMap.h"
#include "shared/vk/VkContext.h"
#include "shared/vk/VkFrameRenderer.h"

#include <memory>
#include <optional>

#include "../../shared/amf/public/common/AMFFactory.h"
#include "../../shared/amf/public/common/AMFSTL.h"
#include "../../shared/amf/public/common/Thread.h"
#include "../../shared/amf/public/include/core/VulkanAMF.h"
#include "../../shared/amf/public/include/components/ComponentCaps.h"
#include "../../shared/amf/public/include/components/PreProcessing.h"
#include "../../shared/amf/public/include/components/VideoConverter.h"
#include "../../shared/amf/public/include/components/VideoEncoderAV1.h"
#include "../../shared/amf/public/include/components/VideoEncoderHEVC.h"
#include "../../shared/amf/public/include/components/VideoEncoderVCE.h"

typedef amf::AMFData* AMFDataPtr;
typedef std::function<void(AMFDataPtr)> AMFDataReceiver;

class AMFPipeline;

class AMFPipe {
public:
    AMFPipe(amf::AMFComponentPtr src, AMFDataReceiver receiver);
    virtual ~AMFPipe();

    void doPassthrough(AMFPipeline* pipeline);

protected:
    amf::AMFComponentPtr m_amfComponentSrc;
    AMFDataReceiver m_receiver;
};

typedef AMFPipe* AMFPipePtr;

class AMFSolidPipe : public AMFPipe {
public:
    AMFSolidPipe(amf::AMFComponentPtr src, amf::AMFComponentPtr dst);

protected:
    void Passthrough(AMFDataPtr);

    amf::AMFComponentPtr m_amfComponentDst;
    std::function<void(amf::AMFData*)> m_beforeSubmit;
public:
    void SetBeforeSubmit(std::function<void(amf::AMFData*)> before);
};

class AMFPipeline {
public:
    AMFPipeline();
    ~AMFPipeline();

    void Connect(AMFPipePtr pipe);
    void Run();
    // Converter and preprocessor pipes only. Slice output drains the encoder itself so each
    // slice can be sent before the next one has finished encoding.
    void RunUpstream();
    // Sub-millisecond sleep using a persistent high-resolution Windows waitable timer (falling
    // back to amf_sleep(1) if unsupported).
    void WaitShort(int64_t waitUs);

protected:
    uint32_t m_timerResolution;
    bool m_timerPeriodActive = false;
    HANDLE m_waitTimer = nullptr;

    std::vector<AMFPipePtr> m_pipes;
};

typedef AMFPipeline* AMFPipelinePtr;

// Video encoder for AMD VCE and VCN.
class VideoEncoderAMF : public VideoEncoder {
public:
    VideoEncoderAMF(std::shared_ptr<CD3DRender> pD3DRender, int width, int height);
    VideoEncoderAMF(std::shared_ptr<balvr::vk::VkContext> vkCtx, int width, int height);
    ~VideoEncoderAMF();

    bool IsVulkan() const { return m_vkCtx != nullptr; }

    void Initialize();
    void Shutdown();

    void Transmit(
        ID3D11Texture2D* pTexture,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    );
    // Transmit is Submit followed by Finish. Per-eye streams submit both eyes before querying
    // either output. The driver can still return an older picture or no picture.
    void Submit(
        ID3D11Texture2D* pTexture,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    );
    // Native Vulkan zero-copy submit: runs rgb_to_yuv directly into AMF's multi-planar VkImage on
    // REALTIME Async Compute and hands it to AMF via CreateSurfaceFromVulkanNative + AMFVulkanSync.
    void SubmitVulkan(
        balvr::vk::VkFrameRenderer& renderer,
        int srcOffsetX,
        uint64_t waitRenderValue,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    );
    // Queries the pipeline and forwards available output. Does nothing if Submit failed.
    void Finish();
    void Receive(AMFDataPtr data);
    // Excludes the opaque core of this eye's active foveal 4:4:4 inset (in eye-local encoded
    // pixels) from RgbToNv12's linear-luminance luma search. Pass size == 0 to disable.
    void SetFovealInsetRect(uint32_t originX, uint32_t originY, uint32_t size);

    // Rewrites the center ROI map for the full-resolution region in each of `views` (across,
    // down), shifted by `centerShift` in -1..1 and filling `viewRatio` of its tile from the top
    // left. Does nothing when the encoder has no center ROI map.
    void UpdateCenterRoi(
        const float viewRatio[2], const float centerShift[2], const uint32_t views[2]
    );
    // Moves the lens-center ROI map of a VR picture to the full-resolution region this frame was
    // packed around: `shifts` [eye][axis] as the FFR pass uploaded them. Rewrites the map only
    // when they change. Does nothing without a center ROI map or for a flat picture.
    void UpdateEyeCenterRoi(const float shifts[2][2]);

private:
    void PrepareCenterRoi(amf::AMFComponentPtr encoder);
    // `tiles` holds views[0] * views[1] entries, row by row.
    bool WriteCenterRoi(
        const float viewRatio[2], const uint32_t views[2], const CenterRoiTile* tiles
    );
    bool WriteEyeCenterRoi(const float shifts[2][2]);
    void AttachCenterRoi(amf::AMFData* data);
    bool ReallocateVkRingSlot(uint32_t slot);
    static const wchar_t* START_TIME_PROPERTY;
    static const wchar_t* FRAME_INDEX_PROPERTY;

    amf::AMFComponentPtr MakeConverter(
        amf::AMF_SURFACE_FORMAT inputFormat,
        int width,
        int height,
        amf::AMF_SURFACE_FORMAT outputFormat
    );
    amf::AMFComponentPtr
    MakePreprocessor(amf::AMF_SURFACE_FORMAT inputFormat, int width, int height);
    amf::AMFComponentPtr MakeEncoder(
        amf::AMF_SURFACE_FORMAT inputFormat,
        int width,
        int height,
        int codec,
        int refreshRate,
        int bitrateInMbits,
        bool requestSliceOutput
    );
    // Sets m_maxBitrate from the encoder's final level, tier and profile, the GPU's cap and the
    // client's decoder. Logs each term.
    void UpdateMaxBitrate(const amf::AMFComponentPtr& encoder, int codec);
    // Target, peak and VBV size for bitRate, with target and peak held to m_maxBitrate.
    // Returns true if the rate-control properties changed and were written to AMF.
    bool SetBitrate(
        const amf::AMFComponentPtr& encoder,
        int codec,
        amf_int64 bitRate,
        amf_int32 frameRate,
        bool startup
    );
    void ApplyDynamicBitrate();
    amf::AMFContextPtr m_amfContext;
    AMFPipelinePtr m_pipeline = nullptr;
    std::vector<amf::AMFComponentPtr> m_amfComponents;

    bool m_factoryInitialized = false;

    std::shared_ptr<CD3DRender> m_d3dRender;
    std::shared_ptr<balvr::vk::VkContext> m_vkCtx;
    // AMFContext1::InitVulkan stores the raw caller pointer without copying the struct, so
    // m_amfVkDevice must outlive m_amfContext.
    amf::AMFVulkanDevice m_amfVkDevice{};
    static constexpr uint32_t kVkYuvRingSize = 4;
    enum class SurfacePropState : uint8_t { Clean, HasRoi, HasIdr };
    enum class RingSlotSemState : uint8_t { Uncaptured, AmfNative, Fallback0, Fallback1 };
    // VCN-native linear multi-planar surfaces allocated by AMFContext::AllocSurface so SubmitInput
    // feeds VCN directly (~0.06 ms) with zero internal detile/copy pass. Our rgb_to_yuv.comp writes
    // directly into their PLANE_0 / PLANE_1 storage views.
    struct VkYuvRingSlot {
        amf::AMFSurfacePtr surface;
        balvr::vk::VkYuvImageResource yuv{};
        // Fallback ping-pong binary semaphores only used if an AMF AllocSurface doesn't provide its own.
        VkSemaphore amfOrigSem = VK_NULL_HANDLE;
        VkSemaphore fallbackSem[2]{};
        RingSlotSemState semState = RingSlotSemState::Uncaptured;
        uint8_t fallbackSignaledMask = 0;
        SurfacePropState propState = SurfacePropState::Clean;

        // Restore AMF's original AllocSurface semaphore before dropping `surface` so AMF destroys
        // its own semaphore (no leak) and never double-destroys `fallbackSem`.
        void ReleaseSurface(balvr::vk::VkContext& ctx) {
            ctx.DestroyYuvImage(yuv);
            if (surface && semState != RingSlotSemState::Uncaptured) {
                if (surface->GetMemoryType() == amf::AMF_MEMORY_VULKAN) {
                    amf::AMFPlane* plane0 = surface->GetPlaneAt(0);
                    auto* view0
                        = plane0 ? static_cast<amf::AMFVulkanView*>(plane0->GetNative()) : nullptr;
                    if (view0 && view0->pSurface) {
                        view0->pSurface->Sync.hSemaphore = amfOrigSem;
                        view0->pSurface->Sync.bSubmitted = false;
                    }
                } else if (semState == RingSlotSemState::Fallback0) {
                    // Surface was converted out of AMF_MEMORY_VULKAN while our fallback semaphore
                    // was installed; detach our handle to avoid double-destroy.
                    fallbackSem[0] = VK_NULL_HANDLE;
                    fallbackSignaledMask &= ~uint8_t{ 1u << 0 };
                } else if (semState == RingSlotSemState::Fallback1) {
                    fallbackSem[1] = VK_NULL_HANDLE;
                    fallbackSignaledMask &= ~uint8_t{ 1u << 1 };
                }
            }
            amfOrigSem = VK_NULL_HANDLE;
            semState = RingSlotSemState::Uncaptured;
            surface = nullptr;
            propState = SurfacePropState::Clean;
        }
    };
    VkYuvRingSlot m_vkRing[kVkYuvRingSize]{};
    uint32_t m_vkYuvCursor = 0;

    bool m_use10bit;
    amf::AMF_SURFACE_FORMAT m_surfaceFormat;
    // RGB to NV12 for the encoder, set for SDR 8-bit H.264 and HEVC. Null when AMF converts.
    std::unique_ptr<RgbToNv12> m_rgbToNv12;
    RgbToNv12::InsetDisc m_fovealInsetDisc;

    int m_codec;
    int m_refreshRate;
    int m_renderWidth;
    int m_renderHeight;
    int m_bitrateInMBits;
    // Highest bitrate this stream may use, in bits per second. 0 when no limit is known. Each eye
    // is its own encoder and decoder, so this holds per stream.
    amf_int64 m_maxBitrate;
    // Highest target the GPU accepts. 0 when unknown.
    amf_int64 m_encoderMaxBitrate = 0;
    // The target SetBitrate holds to: m_maxBitrate, raised when fewer than m_refreshRate frames
    // a second are encoded, because the target is spread over m_refreshRate frames.
    amf_int64 m_bitrateLimit = 0;
    // Last rate-control properties applied to AMF; skip redundant SetProperty calls when steady.
    struct AppliedRateControl {
        amf_int64 bitrate = 0;
        amf_int64 peakBitrate = 0;
        amf_int64 vbvBufferSize = 0;
    };
    std::optional<AppliedRateControl> m_appliedRateControl;

    bool m_hasQueryTimeout;
    bool m_hasPreAnalysis;
    struct CenterRoiState {
        amf::AMFSurfacePtr surface;
        // Cached integer block map so micro-jitter in eye tracking doesn't reallocate and re-upload
        // an identical GRAY32 ROI surface to the GPU every frame.
        std::vector<uint32_t> scratch;
        std::vector<uint32_t> lastValues;
        int lastCols = 0;
        int lastRows = 0;
        // Eye center shifts the ROI map was last written for.
        float eyeShifts[2][2] = {};
        RgbToNv12::InsetDisc insetDisc{};
    };
    std::optional<CenterRoiState> m_centerRoi;

    enum class AmfOutputMode : uint8_t {
        WholeFrame,
        PostEncodePacketize,
        StreamingSlices,
    };
    enum class SliceBoundaryMode : uint8_t {
        Detecting,
        DriverBufferTypeFirstFrame,
        DriverBufferType,
        VclCountFallbackFirstFrame,
        VclCountFallback,
    };
    struct AmfOutputConfig {
        AmfOutputMode mode = AmfOutputMode::WholeFrame;
        int slicesPerFrame = 1;
        SliceBoundaryMode boundaryMode = SliceBoundaryMode::Detecting;

        void ResetToWholeFrame() {
            mode = AmfOutputMode::WholeFrame;
            slicesPerFrame = 1;
            boundaryMode = SliceBoundaryMode::Detecting;
        }
        bool UsesDriverBufferType() const {
            return boundaryMode == SliceBoundaryMode::DriverBufferTypeFirstFrame
                || boundaryMode == SliceBoundaryMode::DriverBufferType;
        }
        bool HasLoggedFirstFrame() const {
            return boundaryMode == SliceBoundaryMode::DriverBufferType
                || boundaryMode == SliceBoundaryMode::VclCountFallback;
        }
        void MarkFirstFrameLogged() {
            if (boundaryMode == SliceBoundaryMode::DriverBufferTypeFirstFrame) {
                boundaryMode = SliceBoundaryMode::DriverBufferType;
            } else if (boundaryMode == SliceBoundaryMode::VclCountFallbackFirstFrame) {
                boundaryMode = SliceBoundaryMode::VclCountFallback;
            }
        }
    };
    enum class FrameDrainPhase : uint8_t {
        Idle,
        Submitted,
        AssemblingSlices,
        Complete,
    };
    struct AmfFrameState {
        FrameDrainPhase phase = FrameDrainPhase::Idle;
        uint64_t submittedTimestampNs = 0;
        uint64_t assemblingTimestampNs = 0;
        bool submittedIsIdr = false;
        bool outputIsIdr = false;
        bool receivedCurrentFrame = false;
        int slicesSeen = 0;
        int buffersSeen = 0;

        void ResetToIdle() {
            phase = FrameDrainPhase::Idle;
            outputIsIdr = false;
            receivedCurrentFrame = false;
            slicesSeen = 0;
            buffersSeen = 0;
        }
        void BeginSubmit(uint64_t ts, bool idr) {
            phase = FrameDrainPhase::Submitted;
            submittedTimestampNs = ts;
            assemblingTimestampNs = ts;
            submittedIsIdr = idr;
            outputIsIdr = false;
            receivedCurrentFrame = false;
            slicesSeen = 0;
            buffersSeen = 0;
        }
        void CompleteFrame() {
            phase = FrameDrainPhase::Complete;
            slicesSeen = 0;
            buffersSeen = 0;
        }
    };

    AmfOutputConfig m_outputConfig{};
    AmfFrameState m_frameState{};
    struct OutputReport {
        amf_pts start = amf_high_precision_clock();
        uint32_t submissions = 0;
        uint32_t inputFull = 0;
        uint32_t inputErrors = 0;
        uint32_t finishesWithoutCurrent = 0;
        uint32_t completed = 0;
        uint32_t older = 0;
        uint32_t newer = 0;
        uint32_t missingTimestamp = 0;
        // Frames closed after slice output went quiet, before every slice arrived.
        uint32_t closedEarly = 0;
        uint32_t latencySamples = 0;
        double latencySumMs = 0;
        double latencyMaxMs = 0;
        uint64_t lastMismatchInput = 0;
        uint64_t lastMismatchOutput = 0;
    } m_outputReport;
    void ReportOutputTiming();

    void ApplyFrameProperties(const amf::AMFSurfacePtr& surface, bool insertIDR);
    void EnableSliceOutput(const amf::AMFComponentPtr& encoder, int codec);
    void DrainEncoder();
};
