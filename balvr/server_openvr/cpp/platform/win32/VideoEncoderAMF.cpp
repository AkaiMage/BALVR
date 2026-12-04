#include "VideoEncoderAMF.h"
#include <cstring>
#include <vector>
#include "BALVR-common/packet_types.h"

#include "balvr_server/Logger.h"
#include "balvr_server/bindings.h"

#include <algorithm>
#include <cmath>
#include <cstdio>
#include <mutex>
#include <string>

#define AMF_THROW_IF(expr)                                                                         \
    {                                                                                              \
        AMF_RESULT res = expr;                                                                     \
        if (res != AMF_OK) {                                                                       \
            throw MakeException("AMF Error %d. %s", res, #expr);                                    \
        }                                                                                          \
    }

const wchar_t* VideoEncoderAMF::START_TIME_PROPERTY = L"StartTimeProperty";
const wchar_t* VideoEncoderAMF::FRAME_INDEX_PROPERTY = L"FrameIndexProperty";

AMFPipe::AMFPipe(amf::AMFComponentPtr src, AMFDataReceiver receiver)
    : m_amfComponentSrc(src)
    , m_receiver(receiver) { }

AMFPipe::~AMFPipe() {
    Debug("AMFPipe::~AMFPipe()  m_amfComponentSrc->Drain\n");
    m_amfComponentSrc->Drain();
}

void AMFPipe::doPassthrough(AMFPipeline* pipeline) {
    amf::AMFDataPtr data = nullptr;
    const auto started = amf_high_precision_clock();
    AMF_RESULT res = m_amfComponentSrc->QueryOutput(&data);

    // QueryTimeout support does not guarantee that QueryOutput waits: even with a nonzero
    // timeout, AMF can return REPEAT immediately. Advancing to the next input then leaves an
    // output queued and can keep one eye a frame behind indefinitely. Retry only empty/repeat
    // responses, within the existing one-second budget; ready output takes no extra query/sleep.
    if (!data && (res == AMF_REPEAT || res == AMF_OK)) {
        auto elapsed = amf_high_precision_clock() - started;
        while (!data && (res == AMF_REPEAT || res == AMF_OK) && elapsed < AMF_SECOND) {
            pipeline->WaitShort(elapsed < 30 * AMF_MILLISECOND ? 200 : 500);
            res = m_amfComponentSrc->QueryOutput(&data);
            elapsed = amf_high_precision_clock() - started;
        }
    }

    if (res == AMF_OK && data) {
        m_receiver(data);
    } else {
        Debug("Failed to get AMF component data. Last status: %d.\n", res);
    }
}

AMFSolidPipe::AMFSolidPipe(amf::AMFComponentPtr src, amf::AMFComponentPtr dst)
    : AMFPipe(src, std::bind(&AMFSolidPipe::Passthrough, this, std::placeholders::_1))
    , m_amfComponentDst(dst) { }

void AMFSolidPipe::SetBeforeSubmit(std::function<void(amf::AMFData*)> before) {
    m_beforeSubmit = std::move(before);
}

void AMFSolidPipe::Passthrough(AMFDataPtr data) {
    if (m_beforeSubmit) {
        m_beforeSubmit(data);
    }
    auto res = m_amfComponentDst->SubmitInput(data);
    switch (res) {
    case AMF_OK:
        break;
    case AMF_INPUT_FULL:
        Debug("m_amfComponentDst->SubmitInput returns AMF_INPUT_FULL.\n");
        break;
    case AMF_NEED_MORE_INPUT:
        Debug("m_amfComponentDst->SubmitInput returns AMF_NEED_MORE_INPUT.\n");
        break;
    default:
        Debug("m_amfComponentDst->SubmitInput returns code %d.\n", res);
        break;
    }
}

AMFPipeline::AMFPipeline()
    : m_pipes() {
    TIMECAPS tc;
    m_timerResolution = timeGetDevCaps(&tc, sizeof(tc)) == TIMERR_NOERROR ? tc.wPeriodMin : 1;
    // Acquire the 1 ms timer period once for the pipeline lifetime instead of toggling it at
    // 180+ Hz on every QueryOutput miss.
    if (timeBeginPeriod(m_timerResolution) == TIMERR_NOERROR) {
        m_timerPeriodActive = true;
    }
#ifdef CREATE_WAITABLE_TIMER_HIGH_RESOLUTION
    m_waitTimer = CreateWaitableTimerExW(
        nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS
    );
#endif
}

AMFPipeline::~AMFPipeline() {
    for (auto& pipe : m_pipes) {
        delete pipe;
    }
    if (m_waitTimer != nullptr) {
        CloseHandle(m_waitTimer);
        m_waitTimer = nullptr;
    }
    if (m_timerPeriodActive) {
        timeEndPeriod(m_timerResolution);
        m_timerPeriodActive = false;
    }
}

void AMFPipeline::WaitShort(int64_t waitUs) {
    if (m_waitTimer != nullptr) {
        LARGE_INTEGER dueTime{};
        dueTime.QuadPart = -(waitUs * 10);
        if (SetWaitableTimer(m_waitTimer, &dueTime, 0, nullptr, nullptr, FALSE)) {
            WaitForSingleObject(m_waitTimer, 5);
            return;
        }
    }
    amf_sleep(1);
}

void AMFPipeline::Connect(AMFPipePtr pipe) { m_pipes.emplace_back(pipe); }

void AMFPipeline::Run() {
    for (auto& pipe : m_pipes) {
        pipe->doPassthrough(this);
    }
}

void AMFPipeline::RunUpstream() {
    if (m_pipes.size() < 2) {
        return;
    }
    for (size_t i = 0; i + 1 < m_pipes.size(); ++i) {
        m_pipes[i]->doPassthrough(this);
    }
}

//
// VideoEncoderAMF
//

static const wchar_t*
AmfProp(int codec, const wchar_t* h264, const wchar_t* hevc, const wchar_t* av1) {
    switch (codec) {
    case BALVR_CODEC_H264:
        return h264;
    case BALVR_CODEC_HEVC:
        return hevc;
    default:
        return av1;
    }
}

static void SetAmfOptInt(const amf::AMFComponentPtr& encoder, const wchar_t* name, long long value) {
    if (name != nullptr && value != -1) {
        encoder->SetProperty(name, static_cast<amf_int64>(value));
    }
}

static amf_int64 AmfPeakBitrate(amf_int64 bitRateIn) {
    const long long percent = Settings_Instance()->m_amf.peakBitratePercent;
    if (percent < 0) {
        return bitRateIn;
    }
    return bitRateIn * percent / 100;
}

static amf_int64
AmfVbvBufferSize(int codec, amf_int64 bitRateIn, amf_int32 frameRate, bool startup) {
    if (frameRate <= 0) {
        frameRate = 1;
    }
    const long long hundredths = Settings_Instance()->m_amf.vbvBufferHundredths;
    if (hundredths >= 0) {
        return static_cast<amf_int64>(bitRateIn / frameRate * (hundredths / 100.0));
    }
    if (codec == BALVR_CODEC_AV1 && startup) {
        return static_cast<amf_int64>(bitRateIn / frameRate * 1.2);
    }
    return static_cast<amf_int64>(bitRateIn / frameRate * 1.1);
}

// MaxBR in kbit/s by level times ten. H.264 from spec Table A-1 (scaled by the profile's
// cpbBrVclFactor), HEVC Main/Main10 from Table A.8 for main and high tier. High tier is not
// defined below level 4, those rows hold 0 and fall back to main tier.
struct LevelMaxBitrate {
    long long level10;
    long long mainKbps;
    long long highKbps;
};

static const LevelMaxBitrate H264_LEVEL_MAX_BITRATE[] = {
    { 10, 64, 0 },     { 11, 192, 0 },    { 12, 384, 0 },    { 13, 768, 0 },    { 20, 2000, 0 },
    { 21, 4000, 0 },   { 22, 4000, 0 },   { 30, 10000, 0 },  { 31, 14000, 0 },  { 32, 20000, 0 },
    { 40, 20000, 0 },  { 41, 50000, 0 },  { 42, 50000, 0 },  { 50, 135000, 0 }, { 51, 240000, 0 },
    { 52, 240000, 0 }, { 60, 240000, 0 }, { 61, 480000, 0 }, { 62, 800000, 0 },
};

static const LevelMaxBitrate HEVC_LEVEL_MAX_BITRATE[] = {
    { 10, 128, 0 },         { 20, 1500, 0 },       { 21, 3000, 0 },       { 30, 6000, 0 },
    { 31, 10000, 0 },       { 40, 12000, 30000 },  { 41, 20000, 50000 },  { 50, 25000, 100000 },
    { 51, 40000, 160000 },  { 52, 60000, 240000 }, { 60, 60000, 240000 }, { 61, 120000, 480000 },
    { 62, 240000, 800000 },
};

// 0 when the table doesn't list the level.
template <size_t N>
static long long
LevelMaxBitrateKbps(const LevelMaxBitrate (&table)[N], long long level10, bool highTier) {
    for (const auto& row : table) {
        if (row.level10 == level10) {
            return highTier && row.highKbps > 0 ? row.highKbps : row.mainKbps;
        }
    }
    return 0;
}

static std::string FormatMbps(long long bps) {
    if (bps <= 0) {
        return "unknown";
    }
    return std::to_string(bps / 1'000'000) + " Mbps";
}

static std::string FormatLevel(long long level10) {
    if (level10 <= 0) {
        return "unknown";
    }
    return std::to_string(level10 / 10) + "." + std::to_string(level10 % 10);
}

// Picks the highest level both the GPU encoder and the client's decoder support, unless the
// user set one. ApplyAmfOverrides runs later and still wins. AV1 keeps AMF's level.
static void ApplyDefaultLevelAndTier(const amf::AMFComponentPtr& encoder, int codec) {
    if (codec != BALVR_CODEC_H264 && codec != BALVR_CODEC_HEVC) {
        return;
    }
    const auto* settings = Settings_Instance();
    const bool hevc = codec == BALVR_CODEC_HEVC;

    amf::AMFCapsPtr caps;
    const bool haveCaps = encoder->GetCaps(&caps) == AMF_OK && caps != nullptr;

    if (settings->m_amf.profileLevel < 0) {
        // AMF's H.264 level enum is the level times ten, its HEVC enum the level times 30.
        const amf_int64 scale = hevc ? 3 : 1;
        amf_int64 level = -1;
        if (haveCaps) {
            caps->GetProperty(
                hevc ? AMF_VIDEO_ENCODER_HEVC_CAP_MAX_LEVEL : AMF_VIDEO_ENCODER_CAP_MAX_LEVEL,
                &level
            );
        }
        if (settings->m_decoderMaxLevel != 0) {
            const amf_int64 decoderLevel = (amf_int64)settings->m_decoderMaxLevel * scale;
            level = level > 0 ? (std::min)(level, decoderLevel) : decoderLevel;
        }
        // With neither side known, AMF's own default stays.
        if (level > 0) {
            encoder->SetProperty(
                hevc ? AMF_VIDEO_ENCODER_HEVC_PROFILE_LEVEL : AMF_VIDEO_ENCODER_PROFILE_LEVEL, level
            );
        }
    }

    if (hevc && settings->m_amf.hevcTier < 0) {
        // Navi 1 (RX 5700 XT) does not report its maximum tier but encodes high tier: with
        // AMF_VIDEO_ENCODER_HEVC_TIER_HIGH the SPS carries general_tier_flag 1. Main tier would
        // hold level 6.1 to 120 Mbps instead of high tier's 480. So an unreported tier is
        // tried as high, and main is kept only when the GPU reports it or rejects high.
        amf_int64 maxTier = AMF_VIDEO_ENCODER_HEVC_TIER_HIGH;
        if (haveCaps) {
            caps->GetProperty(AMF_VIDEO_ENCODER_HEVC_CAP_MAX_TIER, &maxTier);
        }
        // Without decoder limits (a forced software decoder), assume it takes the GPU's tier.
        const bool decoderHighTier
            = settings->m_decoderMaxLevel == 0 || settings->m_decoderHighTier;
        const bool highTier = maxTier >= AMF_VIDEO_ENCODER_HEVC_TIER_HIGH && decoderHighTier;
        if (!highTier
            || encoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_TIER, AMF_VIDEO_ENCODER_HEVC_TIER_HIGH)
                != AMF_OK) {
            encoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_TIER, AMF_VIDEO_ENCODER_HEVC_TIER_MAIN);
        }
    }
}

static void SetAmfUsage(const amf::AMFComponentPtr& encoder, int codec) {
    const unsigned int usage = Settings_Instance()->m_amf.usage;
    if (codec == BALVR_CODEC_H264) {
        amf_int64 value = AMF_VIDEO_ENCODER_USAGE_ULTRA_LOW_LATENCY;
        switch (usage) {
        case 0:
            value = AMF_VIDEO_ENCODER_USAGE_TRANSCODING;
            break;
        case 2:
            value = AMF_VIDEO_ENCODER_USAGE_LOW_LATENCY;
            break;
        case 3:
            value = AMF_VIDEO_ENCODER_USAGE_WEBCAM;
            break;
        case 4:
            value = AMF_VIDEO_ENCODER_USAGE_HIGH_QUALITY;
            break;
        case 5:
            value = AMF_VIDEO_ENCODER_USAGE_LOW_LATENCY_HIGH_QUALITY;
            break;
        case 1:
        default:
            value = AMF_VIDEO_ENCODER_USAGE_ULTRA_LOW_LATENCY;
            break;
        }
        encoder->SetProperty(AMF_VIDEO_ENCODER_USAGE, value);
    } else if (codec == BALVR_CODEC_HEVC) {
        amf_int64 value = AMF_VIDEO_ENCODER_HEVC_USAGE_ULTRA_LOW_LATENCY;
        switch (usage) {
        case 0:
            value = AMF_VIDEO_ENCODER_HEVC_USAGE_TRANSCODING;
            break;
        case 2:
            value = AMF_VIDEO_ENCODER_HEVC_USAGE_LOW_LATENCY;
            break;
        case 3:
            value = AMF_VIDEO_ENCODER_HEVC_USAGE_WEBCAM;
            break;
        case 4:
            value = AMF_VIDEO_ENCODER_HEVC_USAGE_HIGH_QUALITY;
            break;
        case 5:
            value = AMF_VIDEO_ENCODER_HEVC_USAGE_LOW_LATENCY_HIGH_QUALITY;
            break;
        case 1:
        default:
            value = AMF_VIDEO_ENCODER_HEVC_USAGE_ULTRA_LOW_LATENCY;
            break;
        }
        encoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_USAGE, value);
    } else {
        amf_int64 value = AMF_VIDEO_ENCODER_AV1_USAGE_ULTRA_LOW_LATENCY;
        switch (usage) {
        case 0:
            value = AMF_VIDEO_ENCODER_AV1_USAGE_TRANSCODING;
            break;
        case 2:
            value = AMF_VIDEO_ENCODER_AV1_USAGE_LOW_LATENCY;
            break;
        case 3:
            value = AMF_VIDEO_ENCODER_AV1_USAGE_WEBCAM;
            break;
        case 4:
            value = AMF_VIDEO_ENCODER_AV1_USAGE_HIGH_QUALITY;
            break;
        case 5:
            value = AMF_VIDEO_ENCODER_AV1_USAGE_LOW_LATENCY_HIGH_QUALITY;
            break;
        case 1:
        default:
            value = AMF_VIDEO_ENCODER_AV1_USAGE_ULTRA_LOW_LATENCY;
            break;
        }
        encoder->SetProperty(AMF_VIDEO_ENCODER_AV1_USAGE, value);
    }
}

static bool AmfRateControlValue(int codec, unsigned int method, amf_int64* value) {
    if (codec == BALVR_CODEC_H264) {
        switch (method) {
        case 1:
            *value = AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_CONSTANT_QP;
            return true;
        case 2:
            *value = AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_CBR;
            return true;
        case 3:
            *value = AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_PEAK_CONSTRAINED_VBR;
            return true;
        case 4:
            *value = AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_LATENCY_CONSTRAINED_VBR;
            return true;
        case 5:
            *value = AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_QUALITY_VBR;
            return true;
        case 6:
            *value = AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_HIGH_QUALITY_VBR;
            return true;
        case 7:
            *value = AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_HIGH_QUALITY_CBR;
            return true;
        default:
            return false;
        }
    }
    if (codec == BALVR_CODEC_HEVC) {
        switch (method) {
        case 1:
            *value = AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_CONSTANT_QP;
            return true;
        case 2:
            *value = AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_CBR;
            return true;
        case 3:
            *value = AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_PEAK_CONSTRAINED_VBR;
            return true;
        case 4:
            *value = AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_LATENCY_CONSTRAINED_VBR;
            return true;
        case 5:
            *value = AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_QUALITY_VBR;
            return true;
        case 6:
            *value = AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_HIGH_QUALITY_VBR;
            return true;
        case 7:
            *value = AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_HIGH_QUALITY_CBR;
            return true;
        default:
            return false;
        }
    }
    switch (method) {
    case 1:
        *value = AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_CONSTANT_QP;
        return true;
    case 2:
        *value = AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_CBR;
        return true;
    case 3:
        *value = AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_PEAK_CONSTRAINED_VBR;
        return true;
    case 4:
        *value = AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_LATENCY_CONSTRAINED_VBR;
        return true;
    case 5:
        *value = AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_QUALITY_VBR;
        return true;
    case 6:
        *value = AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_HIGH_QUALITY_VBR;
        return true;
    case 7:
        *value = AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_HIGH_QUALITY_CBR;
        return true;
    default:
        return false;
    }
}

static long long Prefer(long long specific, long long fallback) {
    return specific != -1 ? specific : fallback;
}

static void ApplyAmfQualityPreset(const amf::AMFComponentPtr& encoder, int codec, unsigned int preset) {
    if (preset == 0) {
        return;
    }
    if (codec == BALVR_CODEC_H264) {
        amf_int64 value = AMF_VIDEO_ENCODER_QUALITY_PRESET_SPEED;
        switch (preset) {
        case 1:
            value = AMF_VIDEO_ENCODER_QUALITY_PRESET_BALANCED;
            break;
        case 3:
            value = AMF_VIDEO_ENCODER_QUALITY_PRESET_QUALITY;
            break;
        case 4:
            value = AMF_VIDEO_ENCODER_QUALITY_PRESET_HIGH_QUALITY;
            break;
        case 2:
        default:
            value = AMF_VIDEO_ENCODER_QUALITY_PRESET_SPEED;
            break;
        }
        encoder->SetProperty(AMF_VIDEO_ENCODER_QUALITY_PRESET, value);
    } else if (codec == BALVR_CODEC_HEVC) {
        amf_int64 value = AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_SPEED;
        switch (preset) {
        case 1:
            value = AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_BALANCED;
            break;
        case 3:
            value = AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_QUALITY;
            break;
        case 4:
            value = AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_HIGH_QUALITY;
            break;
        case 2:
        default:
            value = AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_SPEED;
            break;
        }
        encoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET, value);
    } else {
        amf_int64 value = AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_SPEED;
        switch (preset) {
        case 1:
            value = AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_BALANCED;
            break;
        case 3:
            value = AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_QUALITY;
            break;
        case 4:
            value = AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_HIGH_QUALITY;
            break;
        case 2:
        default:
            value = AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_SPEED;
            break;
        }
        encoder->SetProperty(AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET, value);
    }
}

static void ApplyAmfOverrides(const amf::AMFComponentPtr& encoder, int codec) {
    const FfiAmfSettings& amf = Settings_Instance()->m_amf;

    ApplyAmfQualityPreset(encoder, codec, amf.qualityPreset);

    amf_int64 rateControl = 0;
    if (AmfRateControlValue(codec, amf.rateControlMethod, &rateControl)) {
        encoder->SetProperty(
            AmfProp(
                codec,
                AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD,
                AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD,
                AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD
            ),
            rateControl
        );
        const bool cbr = amf.rateControlMethod == 2 || amf.rateControlMethod == 7;
        encoder->SetProperty(
            AmfProp(
                codec,
                AMF_VIDEO_ENCODER_FILLER_DATA_ENABLE,
                AMF_VIDEO_ENCODER_HEVC_FILLER_DATA_ENABLE,
                AMF_VIDEO_ENCODER_AV1_FILLER_DATA
            ),
            cbr && Settings_Instance()->m_fillerData
        );
    }

    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_PREENCODE_ENABLE,
            AMF_VIDEO_ENCODER_HEVC_PREENCODE_ENABLE,
            AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_PREENCODE
        ),
        amf.preencode
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_QVBR_QUALITY_LEVEL,
            AMF_VIDEO_ENCODER_HEVC_QVBR_QUALITY_LEVEL,
            AMF_VIDEO_ENCODER_AV1_QVBR_QUALITY_LEVEL
        ),
        amf.qvbrQualityLevel
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_INITIAL_VBV_BUFFER_FULLNESS,
            AMF_VIDEO_ENCODER_HEVC_INITIAL_VBV_BUFFER_FULLNESS,
            AMF_VIDEO_ENCODER_AV1_INITIAL_VBV_BUFFER_FULLNESS
        ),
        amf.initialVbvFullness
    );
    SetAmfOptInt(encoder, AmfProp(codec, AMF_VIDEO_ENCODER_MIN_QP, nullptr, nullptr), amf.minQp);
    SetAmfOptInt(encoder, AmfProp(codec, AMF_VIDEO_ENCODER_MAX_QP, nullptr, nullptr), amf.maxQp);
    SetAmfOptInt(
        encoder,
        AmfProp(codec, nullptr, AMF_VIDEO_ENCODER_HEVC_MIN_QP_I, nullptr),
        Prefer(amf.minQpI, amf.minQp)
    );
    SetAmfOptInt(
        encoder,
        AmfProp(codec, nullptr, AMF_VIDEO_ENCODER_HEVC_MAX_QP_I, nullptr),
        Prefer(amf.maxQpI, amf.maxQp)
    );
    SetAmfOptInt(
        encoder,
        AmfProp(codec, nullptr, AMF_VIDEO_ENCODER_HEVC_MIN_QP_P, nullptr),
        Prefer(amf.minQpP, amf.minQp)
    );
    SetAmfOptInt(
        encoder,
        AmfProp(codec, nullptr, AMF_VIDEO_ENCODER_HEVC_MAX_QP_P, nullptr),
        Prefer(amf.maxQpP, amf.maxQp)
    );
    SetAmfOptInt(
        encoder,
        AmfProp(codec, AMF_VIDEO_ENCODER_QP_I, AMF_VIDEO_ENCODER_HEVC_QP_I, nullptr),
        amf.qpI
    );
    SetAmfOptInt(
        encoder,
        AmfProp(codec, AMF_VIDEO_ENCODER_QP_P, AMF_VIDEO_ENCODER_HEVC_QP_P, nullptr),
        amf.qpP
    );
    SetAmfOptInt(encoder, AmfProp(codec, AMF_VIDEO_ENCODER_QP_B, nullptr, nullptr), amf.qpB);
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_MAX_AU_SIZE,
            AMF_VIDEO_ENCODER_HEVC_MAX_AU_SIZE,
            AMF_VIDEO_ENCODER_AV1_MAX_COMPRESSED_FRAME_SIZE
        ),
        amf.maxAuSize
    );
    SetAmfOptInt(
        encoder,
        AmfProp(codec, AMF_VIDEO_ENCODER_IDR_PERIOD, AMF_VIDEO_ENCODER_HEVC_GOP_SIZE, AMF_VIDEO_ENCODER_AV1_GOP_SIZE),
        amf.gopSize
    );
    SetAmfOptInt(
        encoder,
        AmfProp(codec, nullptr, AMF_VIDEO_ENCODER_HEVC_NUM_GOPS_PER_IDR, nullptr),
        amf.hevcGopsPerIdr
    );
    SetAmfOptInt(
        encoder,
        AmfProp(codec, AMF_VIDEO_ENCODER_INTRA_PERIOD, nullptr, AMF_VIDEO_ENCODER_AV1_INTRA_PERIOD),
        amf.intraPeriod
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_MAX_NUM_REFRAMES,
            AMF_VIDEO_ENCODER_HEVC_MAX_NUM_REFRAMES,
            AMF_VIDEO_ENCODER_AV1_MAX_NUM_REFRAMES
        ),
        amf.maxRefFrames
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_INTRA_REFRESH_NUM_MBS_PER_SLOT,
            AMF_VIDEO_ENCODER_HEVC_INTRA_REFRESH_NUM_CTBS_PER_SLOT,
            nullptr
        ),
        amf.intraRefreshSize
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_SLICES_PER_FRAME,
            AMF_VIDEO_ENCODER_HEVC_SLICES_PER_FRAME,
            AMF_VIDEO_ENCODER_AV1_TILES_PER_FRAME
        ),
        amf.slicesPerFrame
    );
    SetAmfOptInt(
        encoder,
        AmfProp(codec, AMF_VIDEO_ENCODER_HEADER_INSERTION_SPACING, nullptr, nullptr),
        amf.headerInsertionSpacing
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            nullptr,
            AMF_VIDEO_ENCODER_HEVC_HEADER_INSERTION_MODE,
            AMF_VIDEO_ENCODER_AV1_HEADER_INSERTION_MODE
        ),
        amf.headerInsertionMode
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_B_PIC_PATTERN,
            nullptr,
            AMF_VIDEO_ENCODER_AV1_B_PIC_PATTERN
        ),
        amf.bPicPattern
    );
    SetAmfOptInt(
        encoder,
        AmfProp(codec, AMF_VIDEO_ENCODER_B_PIC_DELTA_QP, nullptr, nullptr),
        amf.bPicDeltaQp
    );
    SetAmfOptInt(
        encoder,
        AmfProp(codec, AMF_VIDEO_ENCODER_REF_B_PIC_DELTA_QP, nullptr, nullptr),
        amf.refBPicDeltaQp
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_MAX_CONSECUTIVE_BPICTURES,
            nullptr,
            AMF_VIDEO_ENCODER_AV1_MAX_CONSECUTIVE_BPICTURES
        ),
        amf.maxConsecutiveBFrames
    );
    SetAmfOptInt(
        encoder,
        AmfProp(codec, AMF_VIDEO_ENCODER_B_REFERENCE_ENABLE, nullptr, nullptr),
        amf.bReference
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_MAX_LTR_FRAMES,
            AMF_VIDEO_ENCODER_HEVC_MAX_LTR_FRAMES,
            AMF_VIDEO_ENCODER_AV1_MAX_LTR_FRAMES
        ),
        amf.maxLtrFrames
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_LTR_MODE,
            AMF_VIDEO_ENCODER_HEVC_LTR_MODE,
            AMF_VIDEO_ENCODER_AV1_LTR_MODE
        ),
        amf.ltrMode
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_PROFILE_LEVEL,
            AMF_VIDEO_ENCODER_HEVC_PROFILE_LEVEL,
            AMF_VIDEO_ENCODER_AV1_LEVEL
        ),
        amf.profileLevel
    );
    SetAmfOptInt(
        encoder, AmfProp(codec, nullptr, AMF_VIDEO_ENCODER_HEVC_TIER, nullptr), amf.hevcTier
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec, nullptr, AMF_VIDEO_ENCODER_HEVC_INPUT_QUEUE_SIZE, AMF_VIDEO_ENCODER_AV1_INPUT_QUEUE_SIZE
        ),
        amf.inputQueueSize
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_INSTANCE_INDEX,
            AMF_VIDEO_ENCODER_HEVC_INSTANCE_INDEX,
            AMF_VIDEO_ENCODER_AV1_ENCODER_INSTANCE_INDEX
        ),
        amf.encoderInstance
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_MAX_NUM_TEMPORAL_LAYERS,
            AMF_VIDEO_ENCODER_HEVC_MAX_NUM_TEMPORAL_LAYERS,
            AMF_VIDEO_ENCODER_AV1_MAX_NUM_TEMPORAL_LAYERS
        ),
        amf.maxTemporalLayers
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_NUM_TEMPORAL_ENHANCMENT_LAYERS,
            AMF_VIDEO_ENCODER_HEVC_NUM_TEMPORAL_LAYERS,
            AMF_VIDEO_ENCODER_AV1_NUM_TEMPORAL_LAYERS
        ),
        amf.numTemporalLayers
    );
    if (codec == BALVR_CODEC_HEVC && amf.deblocking != -1) {
        // The HEVC property is a disable flag. On in the UI enables the filter.
        encoder->SetProperty(
            AMF_VIDEO_ENCODER_HEVC_DE_BLOCKING_FILTER_DISABLE, amf.deblocking == 0
        );
    } else {
        SetAmfOptInt(
            encoder,
            AmfProp(codec, AMF_VIDEO_ENCODER_DE_BLOCKING_FILTER, nullptr, nullptr),
            amf.deblocking
        );
    }
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_ENFORCE_HRD,
            AMF_VIDEO_ENCODER_HEVC_ENFORCE_HRD,
            AMF_VIDEO_ENCODER_AV1_ENFORCE_HRD
        ),
        amf.enforceHrd
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_RATE_CONTROL_SKIP_FRAME_ENABLE,
            AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_SKIP_FRAME_ENABLE,
            AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_SKIP_FRAME
        ),
        amf.skipFrame
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_LOWLATENCY_MODE,
            AMF_VIDEO_ENCODER_HEVC_LOWLATENCY_MODE,
            nullptr
        ),
        amf.lowLatencyMode
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec, AMF_VIDEO_ENCODER_MOTION_HALF_PIXEL, AMF_VIDEO_ENCODER_HEVC_MOTION_HALF_PIXEL, nullptr
        ),
        amf.halfPixel
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_MOTION_QUARTERPIXEL,
            AMF_VIDEO_ENCODER_HEVC_MOTION_QUARTERPIXEL,
            nullptr
        ),
        amf.quarterPixel
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec, AMF_VIDEO_ENCODER_ADAPTIVE_MINIGOP, nullptr, AMF_VIDEO_ENCODER_AV1_ADAPTIVE_MINIGOP
        ),
        amf.adaptiveMiniGop
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_ENABLE_SMART_ACCESS_VIDEO,
            AMF_VIDEO_ENCODER_HEVC_ENABLE_SMART_ACCESS_VIDEO,
            AMF_VIDEO_ENCODER_AV1_ENABLE_SMART_ACCESS_VIDEO
        ),
        amf.smartAccessVideo
    );
    SetAmfOptInt(
        encoder,
        AmfProp(
            codec,
            nullptr,
            AMF_VIDEO_ENCODER_HEVC_MULTI_HW_INSTANCE_ENCODE,
            AMF_VIDEO_ENCODER_AV1_MULTI_HW_INSTANCE_ENCODE
        ),
        amf.multiHwInstance
    );

    SetAmfOptInt(encoder, AMF_PA_LOOKAHEAD_BUFFER_DEPTH, amf.paLookaheadDepth);
    SetAmfOptInt(encoder, AMF_PA_SCENE_CHANGE_DETECTION_ENABLE, amf.paSceneChangeDetection);
    SetAmfOptInt(encoder, AMF_PA_SCENE_CHANGE_DETECTION_SENSITIVITY, amf.paSceneChangeSensitivity);
    SetAmfOptInt(encoder, AMF_PA_STATIC_SCENE_DETECTION_ENABLE, amf.paStaticSceneDetection);
    SetAmfOptInt(encoder, AMF_PA_STATIC_SCENE_DETECTION_SENSITIVITY, amf.paStaticSceneSensitivity);
    SetAmfOptInt(encoder, AMF_PA_FRAME_SAD_ENABLE, amf.paFrameSad);
    SetAmfOptInt(encoder, AMF_PA_ACTIVITY_TYPE, amf.paActivityType);
    SetAmfOptInt(encoder, AMF_PA_LTR_ENABLE, amf.paLtr);
    SetAmfOptInt(encoder, AMF_PA_PAQ_MODE, amf.paPaqMode);
    SetAmfOptInt(encoder, AMF_PA_TAQ_MODE, amf.paTaqMode);
    SetAmfOptInt(encoder, AMF_PA_HIGH_MOTION_QUALITY_BOOST_MODE, amf.paHmqbMode);
    SetAmfOptInt(encoder, AMF_PA_CAQ_STRENGTH, amf.paCaqStrength);
    SetAmfOptInt(encoder, AMF_PA_INITIAL_QP_AFTER_SCENE_CHANGE, amf.paInitialQpAfterSceneChange);
    SetAmfOptInt(encoder, AMF_PA_MAX_QP_BEFORE_FORCE_SKIP, amf.paMaxQpBeforeForceSkip);

    if (codec == BALVR_CODEC_AV1) {
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_ENCODING_LATENCY_MODE, amf.av1LatencyMode);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_CDEF_MODE, amf.av1CdefMode);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_AQ_MODE, amf.av1AqMode);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_SCREEN_CONTENT_TOOLS, amf.av1ScreenContentTools);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_PALETTE_MODE, amf.av1PaletteMode);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_FORCE_INTEGER_MV, amf.av1ForceIntegerMv);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_ERROR_RESILIENT_MODE, amf.av1ErrorResilientMode);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_CDF_UPDATE, amf.av1CdfUpdate);
        SetAmfOptInt(
            encoder, AMF_VIDEO_ENCODER_AV1_CDF_FRAME_END_UPDATE_MODE, amf.av1CdfFrameEndUpdate
        );
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_ALIGNMENT_MODE, amf.av1AlignmentMode);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_INTRA_REFRESH_MODE, amf.av1IntraRefreshMode);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_INTRAREFRESH_STRIPES, amf.av1IntraRefreshStripes);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_MIN_Q_INDEX_INTRA, amf.av1MinQIndexIntra);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_MAX_Q_INDEX_INTRA, amf.av1MaxQIndexIntra);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_MIN_Q_INDEX_INTER, amf.av1MinQIndexInter);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_MAX_Q_INDEX_INTER, amf.av1MaxQIndexInter);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_Q_INDEX_INTRA, amf.av1QIndexIntra);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_Q_INDEX_INTER, amf.av1QIndexInter);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_MIN_Q_INDEX_INTER_B, amf.av1MinQIndexInterB);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_MAX_Q_INDEX_INTER_B, amf.av1MaxQIndexInterB);
        SetAmfOptInt(encoder, AMF_VIDEO_ENCODER_AV1_Q_INDEX_INTER_B, amf.av1QIndexInterB);
    }
}

VideoEncoderAMF::VideoEncoderAMF(std::shared_ptr<CD3DRender> d3dRender, int width, int height)
    : m_d3dRender(d3dRender)
    , m_codec(Settings_Instance()->m_codec)
    , m_refreshRate(Settings_Instance()->m_refreshRate)
    , m_renderWidth(width)
    , m_renderHeight(height)
    , m_bitrateInMBits(30)
    , m_maxBitrate(0)
    , m_surfaceFormat(amf::AMF_SURFACE_RGBA)
    , m_use10bit(Settings_Instance()->m_use10bitEncoder)
    , m_hasQueryTimeout(false)
    , m_hasPreAnalysis(false) {
    if (Settings_Instance()->m_enableHdr) {
        // Bypass preprocessor and converters for HDR, since it will already be YUV
        m_surfaceFormat = m_use10bit ? amf::AMF_SURFACE_P010 : amf::AMF_SURFACE_NV12;
    }
}

VideoEncoderAMF::VideoEncoderAMF(
    std::shared_ptr<balvr::vk::VkContext> vkCtx, int width, int height
)
    : m_vkCtx(std::move(vkCtx))
    , m_codec(Settings_Instance()->m_codec)
    , m_refreshRate(Settings_Instance()->m_refreshRate)
    , m_renderWidth(width)
    , m_renderHeight(height)
    , m_bitrateInMBits(30)
    , m_maxBitrate(0)
    , m_surfaceFormat(
          Settings_Instance()->m_use10bitEncoder ? amf::AMF_SURFACE_P010 : amf::AMF_SURFACE_NV12
      )
    , m_use10bit(Settings_Instance()->m_use10bitEncoder)
    , m_hasQueryTimeout(false)
    , m_hasPreAnalysis(false) { }

VideoEncoderAMF::~VideoEncoderAMF() {
    if (m_factoryInitialized) {
        Shutdown();
    }
}

void VideoEncoderAMF::UpdateMaxBitrate(const amf::AMFComponentPtr& encoder, int codec) {
    const auto* settings = Settings_Instance();

    std::string description;
    long long levelBps = 0;
    const wchar_t* capName = nullptr;
    char buffer[128];
    switch (codec) {
    case BALVR_CODEC_H264: {
        capName = AMF_VIDEO_ENCODER_CAP_MAX_BITRATE;
        amf_int64 level = -1;
        amf_int64 profile = -1;
        encoder->GetProperty(AMF_VIDEO_ENCODER_PROFILE_LEVEL, &level);
        encoder->GetProperty(AMF_VIDEO_ENCODER_PROFILE, &profile);
        const char* profileName = "unknown profile";
        long long cpbBrVclFactor = 1000;
        switch (profile) {
        case AMF_VIDEO_ENCODER_PROFILE_BASELINE:
            profileName = "Baseline";
            break;
        case AMF_VIDEO_ENCODER_PROFILE_CONSTRAINED_BASELINE:
            profileName = "Constrained Baseline";
            break;
        case AMF_VIDEO_ENCODER_PROFILE_MAIN:
            profileName = "Main";
            break;
        case AMF_VIDEO_ENCODER_PROFILE_HIGH:
            profileName = "High";
            cpbBrVclFactor = 1250;
            break;
        case AMF_VIDEO_ENCODER_PROFILE_CONSTRAINED_HIGH:
            profileName = "Constrained High";
            cpbBrVclFactor = 1250;
            break;
        }
        levelBps = LevelMaxBitrateKbps(H264_LEVEL_MAX_BITRATE, level, false) * cpbBrVclFactor;
        snprintf(
            buffer, sizeof(buffer), "H.264 level %s %s", FormatLevel(level).c_str(), profileName
        );
        description = buffer;
        break;
    }
    case BALVR_CODEC_HEVC: {
        capName = AMF_VIDEO_ENCODER_HEVC_CAP_MAX_BITRATE;
        amf_int64 level = -1;
        amf_int64 profile = -1;
        amf_int64 tier = AMF_VIDEO_ENCODER_HEVC_TIER_MAIN;
        encoder->GetProperty(AMF_VIDEO_ENCODER_HEVC_PROFILE_LEVEL, &level);
        encoder->GetProperty(AMF_VIDEO_ENCODER_HEVC_PROFILE, &profile);
        encoder->GetProperty(AMF_VIDEO_ENCODER_HEVC_TIER, &tier);
        // AMF's HEVC level enum is the level times 30.
        const long long level10 = level > 0 && level % 3 == 0 ? level / 3 : -1;
        const bool highTier = tier == AMF_VIDEO_ENCODER_HEVC_TIER_HIGH;
        const char* profileName = "unknown profile";
        if (profile == AMF_VIDEO_ENCODER_HEVC_PROFILE_MAIN) {
            profileName = "Main";
        } else if (profile == AMF_VIDEO_ENCODER_HEVC_PROFILE_MAIN_10) {
            profileName = "Main10";
        }
        // Main and Main10 both have a cpbBrVclFactor of 1000.
        levelBps = LevelMaxBitrateKbps(HEVC_LEVEL_MAX_BITRATE, level10, highTier) * 1000;
        snprintf(
            buffer,
            sizeof(buffer),
            "HEVC level %s %s %s tier",
            FormatLevel(level10).c_str(),
            profileName,
            highTier ? "high" : "main"
        );
        description = buffer;
        break;
    }
    default:
        // AV1 levels aren't tracked, the encoder and decoder bound it.
        capName = AMF_VIDEO_ENCODER_AV1_CAP_MAX_BITRATE;
        description = "AV1";
        break;
    }

    amf_int64 encoderBps = 0;
    amf::AMFCapsPtr caps;
    if (encoder->GetCaps(&caps) == AMF_OK && caps != nullptr) {
        caps->GetProperty(capName, &encoderBps);
    }
    const long long decoderBps = (long long)settings->m_decoderMaxBitrate;

    long long maxBitrate = 0;
    for (long long term : { levelBps, (long long)encoderBps, decoderBps }) {
        if (term > 0 && (maxBitrate == 0 || term < maxBitrate)) {
            maxBitrate = term;
        }
    }
    m_maxBitrate = maxBitrate;
    m_encoderMaxBitrate = encoderBps;
    m_bitrateLimit = maxBitrate;

    if (codec == BALVR_CODEC_H264 || codec == BALVR_CODEC_HEVC) {
        description += ": level " + FormatMbps(levelBps) + ", ";
    } else {
        description += ": ";
    }
    description += "encoder " + FormatMbps(encoderBps) + ", decoder " + FormatMbps(decoderBps)
        + " -> " + (maxBitrate > 0 ? FormatMbps(maxBitrate) + " per stream" : "no limit");
    Info("%s\n", description.c_str());
}

bool VideoEncoderAMF::SetBitrate(
    const amf::AMFComponentPtr& encoder,
    int codec,
    amf_int64 bitRate,
    amf_int32 frameRate,
    bool startup
) {
    amf_int64 peak = AmfPeakBitrate(bitRate);
    if (m_bitrateLimit > 0) {
        bitRate = (std::min)(bitRate, (amf_int64)m_bitrateLimit);
        // The peak percentage can push the peak past the limit even when the target fits.
        peak = (std::min)(AmfPeakBitrate(bitRate), (amf_int64)m_bitrateLimit);
    }
    const amf_int64 vbv = AmfVbvBufferSize(codec, bitRate, frameRate, startup);
    if (!startup && m_appliedRateControl && bitRate == m_appliedRateControl->bitrate
        && peak == m_appliedRateControl->peakBitrate && vbv == m_appliedRateControl->vbvBufferSize) {
        return false;
    }
    m_appliedRateControl = AppliedRateControl{ bitRate, peak, vbv };
    encoder->SetProperty(
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_TARGET_BITRATE,
            AMF_VIDEO_ENCODER_HEVC_TARGET_BITRATE,
            AMF_VIDEO_ENCODER_AV1_TARGET_BITRATE
        ),
        bitRate
    );
    encoder->SetProperty(
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_PEAK_BITRATE,
            AMF_VIDEO_ENCODER_HEVC_PEAK_BITRATE,
            AMF_VIDEO_ENCODER_AV1_PEAK_BITRATE
        ),
        peak
    );
    encoder->SetProperty(
        AmfProp(
            codec,
            AMF_VIDEO_ENCODER_VBV_BUFFER_SIZE,
            AMF_VIDEO_ENCODER_HEVC_VBV_BUFFER_SIZE,
            AMF_VIDEO_ENCODER_AV1_VBV_BUFFER_SIZE
        ),
        vbv
    );
    return true;
}

amf::AMFComponentPtr VideoEncoderAMF::MakeEncoder(
    amf::AMF_SURFACE_FORMAT inputFormat,
    int width,
    int height,
    int codec,
    int refreshRate,
    int bitrateInMbits,
    bool requestSliceOutput
) {
    const wchar_t* pCodec;

    amf_int32 frameRateIn = refreshRate;
    amf_int64 bitRateIn = bitrateInMbits * 1'000'000L; // in bits

    switch (codec) {
    case BALVR_CODEC_H264:
        if (m_use10bit) {
            throw MakeException("H.264 10-bit encoding is not supported");
        }
        pCodec = AMFVideoEncoderVCE_AVC;
        break;
    case BALVR_CODEC_HEVC:
        pCodec = AMFVideoEncoder_HEVC;
        break;
    case BALVR_CODEC_AV1:
        pCodec = AMFVideoEncoder_AV1;
        break;
    default:
        throw MakeException("Unsupported video encoding %d", codec);
    }

    amf::AMFComponentPtr amfEncoder;
    // Create encoder component.
    AMF_THROW_IF(g_AMFFactory.GetFactory()->CreateComponent(m_amfContext, pCodec, &amfEncoder));

    switch (codec) {
    case BALVR_CODEC_H264: {
        SetAmfUsage(amfEncoder, BALVR_CODEC_H264);
        switch (Settings_Instance()->m_h264Profile) {
        case BALVR_H264_PROFILE_BASELINE:
            amfEncoder->SetProperty(AMF_VIDEO_ENCODER_PROFILE, AMF_VIDEO_ENCODER_PROFILE_BASELINE);
            break;
        case BALVR_H264_PROFILE_MAIN:
            amfEncoder->SetProperty(AMF_VIDEO_ENCODER_PROFILE, AMF_VIDEO_ENCODER_PROFILE_MAIN);
            break;
        default:
        case BALVR_H264_PROFILE_HIGH:
            amfEncoder->SetProperty(AMF_VIDEO_ENCODER_PROFILE, AMF_VIDEO_ENCODER_PROFILE_HIGH);
            break;
        }
        ApplyDefaultLevelAndTier(amfEncoder, BALVR_CODEC_H264);
        switch (Settings_Instance()->m_rateControlMode) {
        case BALVR_CBR:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD, AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_CBR
            );
            // Required for CBR to work correctly
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_FILLER_DATA_ENABLE, Settings_Instance()->m_fillerData
            );
            break;
        case BALVR_VBR:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD,
                AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_LATENCY_CONSTRAINED_VBR
            );
            break;
        }

        switch (Settings_Instance()->m_entropyCoding) {
        case BALVR_CABAC:
            amfEncoder->SetProperty(AMF_VIDEO_ENCODER_CABAC_ENABLE, AMF_VIDEO_ENCODER_CABAC);
            break;
        case BALVR_CAVLC:
            amfEncoder->SetProperty(AMF_VIDEO_ENCODER_CABAC_ENABLE, AMF_VIDEO_ENCODER_CALV);
            break;
        }

        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_FRAMESIZE, ::AMFConstructSize(width, height));
        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_FRAMERATE, ::AMFConstructRate(frameRateIn, 1));
        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_B_PIC_PATTERN, 0);

        switch (Settings_Instance()->m_encoderQualityPreset) {
        case BALVR_QUALITY:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_QUALITY_PRESET, AMF_VIDEO_ENCODER_QUALITY_PRESET_QUALITY
            );
            break;
        case BALVR_BALANCED:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_QUALITY_PRESET, AMF_VIDEO_ENCODER_QUALITY_PRESET_BALANCED
            );
            break;
        case BALVR_SPEED:
        default:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_QUALITY_PRESET, AMF_VIDEO_ENCODER_QUALITY_PRESET_SPEED
            );
            break;
        }

        amf::AMFCapsPtr caps;
        if (amfEncoder->GetCaps(&caps) == AMF_OK) {
            caps->GetProperty(AMF_VIDEO_ENCODER_CAP_PRE_ANALYSIS, &m_hasPreAnalysis);
            caps->GetProperty(AMF_VIDEO_ENCODER_CAPS_QUERY_TIMEOUT_SUPPORT, &m_hasQueryTimeout);
        }

        if (Settings_Instance()->m_enableAmfPreAnalysis) {
            if (!Settings_Instance()->m_useAmfPreproc || Settings_Instance()->m_use10bitEncoder) {
                Warn("Pre-analysis could not be enabled because \"Use preproc\" is not enabled or "
                     "\"Reduce color banding\" is enabled.");
            } else if (m_hasPreAnalysis) {
                Warn("Enabling h264 pre-analysis. You may experience higher latency when this is "
                     "enabled.");
                amfEncoder->SetProperty(
                    AMF_VIDEO_ENCODER_PRE_ANALYSIS_ENABLE,
                    Settings_Instance()->m_enableAmfPreAnalysis
                );
            } else {
                Warn("Pre-analysis could not be enabled because your GPU does not support it for "
                     "h264 encoding.");
            }
        }

        // Enable Full Range
        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_FULL_RANGE_COLOR, true);

        // Use BT.2020 for HDR encoding, BT.709 otherwise.
        if (Settings_Instance()->m_enableHdr) {
            // Also specify the input formats for HDR to prevent incorrect color conversions
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_INPUT_COLOR_PROFILE, AMF_VIDEO_CONVERTER_COLOR_PROFILE_FULL_2020
            );
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_INPUT_TRANSFER_CHARACTERISTIC,
                AMF_COLOR_TRANSFER_CHARACTERISTIC_GAMMA22
            ); // sRGB
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_INPUT_COLOR_PRIMARIES, AMF_COLOR_PRIMARIES_BT2020
            );

            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_OUTPUT_COLOR_PROFILE, AMF_VIDEO_CONVERTER_COLOR_PROFILE_FULL_2020
            );
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_OUTPUT_TRANSFER_CHARACTERISTIC,
                AMF_COLOR_TRANSFER_CHARACTERISTIC_GAMMA22
            ); // sRGB
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_OUTPUT_COLOR_PRIMARIES, AMF_COLOR_PRIMARIES_BT2020
            );
        } else {
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_OUTPUT_COLOR_PROFILE, AMF_VIDEO_CONVERTER_COLOR_PROFILE_FULL_709
            );
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_OUTPUT_TRANSFER_CHARACTERISTIC,
                AMF_COLOR_TRANSFER_CHARACTERISTIC_GAMMA22
            ); // sRGB
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_OUTPUT_COLOR_PRIMARIES, AMF_COLOR_PRIMARIES_BT709
            );
            if (m_rgbToNv12 || m_vkCtx) {
                // Already full-range BT.709: AMF must not convert it again.
                amfEncoder->SetProperty(
                    AMF_VIDEO_ENCODER_INPUT_COLOR_PROFILE,
                    AMF_VIDEO_CONVERTER_COLOR_PROFILE_FULL_709
                );
            }
        }

        // No noticable performance difference and should improve subjective quality by allocating
        // more bits to smooth areas
        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_ENABLE_VBAQ, Settings_Instance()->m_enableVbaq);

        // May impact performance but improves quality in high-motion areas
        amfEncoder->SetProperty(
            AMF_VIDEO_ENCODER_HIGH_MOTION_QUALITY_BOOST_ENABLE, Settings_Instance()->m_enableAmfHmqb
        );

        // Turns Off IDR/I Frames
        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_IDR_PERIOD, 0);

        // Disable AUD to produce the same stream format as VideoEncoderNVENC.
        // FIXME: This option doesn't work in 22.10.3, but works in versions prior 22.5.1
        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_INSERT_AUD, false);

        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_MAX_NUM_REFRAMES, 0);

        if (m_hasQueryTimeout) {
            amfEncoder->SetProperty(AMF_VIDEO_ENCODER_QUERY_TIMEOUT, 1000); // 1s timeout
        }

        ApplyAmfOverrides(amfEncoder, BALVR_CODEC_H264);
        break;
    }
    case BALVR_CODEC_HEVC: {
        SetAmfUsage(amfEncoder, BALVR_CODEC_HEVC);
        switch (Settings_Instance()->m_rateControlMode) {
        case BALVR_CBR:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD,
                AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_CBR
            );
            // Required for CBR to work correctly
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_FILLER_DATA_ENABLE, Settings_Instance()->m_fillerData
            );
            break;
        case BALVR_VBR:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD,
                AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_LATENCY_CONSTRAINED_VBR
            );
            break;
        }
        ApplyDefaultLevelAndTier(amfEncoder, BALVR_CODEC_HEVC);
        amfEncoder->SetProperty(
            AMF_VIDEO_ENCODER_HEVC_FRAMESIZE, ::AMFConstructSize(width, height)
        );
        amfEncoder->SetProperty(
            AMF_VIDEO_ENCODER_HEVC_FRAMERATE, ::AMFConstructRate(frameRateIn, 1)
        );

        switch (Settings_Instance()->m_encoderQualityPreset) {
        case BALVR_QUALITY:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET, AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_QUALITY
            );
            break;
        case BALVR_BALANCED:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET,
                AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_BALANCED
            );
            break;
        case BALVR_SPEED:
        default:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET, AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_SPEED
            );
            break;
        }

        if (m_use10bit) {
            amfEncoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_COLOR_BIT_DEPTH, AMF_COLOR_BIT_DEPTH_10);
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_PROFILE, AMF_VIDEO_ENCODER_HEVC_PROFILE_MAIN_10
            );
        } else {
            amfEncoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_COLOR_BIT_DEPTH, AMF_COLOR_BIT_DEPTH_8);
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_PROFILE, AMF_VIDEO_ENCODER_HEVC_PROFILE_MAIN
            );
        }

        amf::AMFCapsPtr caps;
        if (amfEncoder->GetCaps(&caps) == AMF_OK) {
            caps->GetProperty(AMF_VIDEO_ENCODER_HEVC_CAP_PRE_ANALYSIS, &m_hasPreAnalysis);
            caps->GetProperty(
                AMF_VIDEO_ENCODER_CAPS_HEVC_QUERY_TIMEOUT_SUPPORT, &m_hasQueryTimeout
            );
        }

        if (Settings_Instance()->m_enableAmfPreAnalysis) {
            if (!Settings_Instance()->m_useAmfPreproc || Settings_Instance()->m_use10bitEncoder) {
                Warn("Pre-analysis could not be enabled because \"Use preproc\" is not enabled or "
                     "\"Reduce color banding\" is enabled.");
            } else if (m_hasPreAnalysis) {
                Warn("Enabling HEVC pre-analysis. You may experience higher latency when this is "
                     "enabled.");
                amfEncoder->SetProperty(
                    AMF_VIDEO_ENCODER_HEVC_PRE_ANALYSIS_ENABLE,
                    Settings_Instance()->m_enableAmfPreAnalysis
                );
            } else {
                Warn("Pre-analysis could not be enabled because your GPU does not support it for "
                     "HEVC encoding.");
            }
        }

        // Enable Full Range
        amfEncoder->SetProperty(
            AMF_VIDEO_ENCODER_HEVC_NOMINAL_RANGE, AMF_VIDEO_ENCODER_HEVC_NOMINAL_RANGE_FULL
        );

        // Use BT.2020 for HDR encoding, BT.709 otherwise.
        if (Settings_Instance()->m_enableHdr) {
            // Also specify the input formats for HDR to prevent incorrect color conversions
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_INPUT_COLOR_PROFILE,
                AMF_VIDEO_CONVERTER_COLOR_PROFILE_FULL_2020
            );
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_INPUT_TRANSFER_CHARACTERISTIC,
                AMF_COLOR_TRANSFER_CHARACTERISTIC_GAMMA22
            ); // sRGB
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_INPUT_COLOR_PRIMARIES, AMF_COLOR_PRIMARIES_BT2020
            );

            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_OUTPUT_COLOR_PROFILE,
                AMF_VIDEO_CONVERTER_COLOR_PROFILE_FULL_2020
            );
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_OUTPUT_TRANSFER_CHARACTERISTIC,
                AMF_COLOR_TRANSFER_CHARACTERISTIC_GAMMA22
            ); // sRGB
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_OUTPUT_COLOR_PRIMARIES, AMF_COLOR_PRIMARIES_BT2020
            );
        } else {
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_OUTPUT_COLOR_PROFILE,
                AMF_VIDEO_CONVERTER_COLOR_PROFILE_FULL_709
            );
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_OUTPUT_TRANSFER_CHARACTERISTIC,
                AMF_COLOR_TRANSFER_CHARACTERISTIC_GAMMA22
            ); // sRGB
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_OUTPUT_COLOR_PRIMARIES, AMF_COLOR_PRIMARIES_BT709
            );
            if (m_rgbToNv12 || m_vkCtx) {
                // Already full-range BT.709 (NV12 or P010): AMF must not convert it again.
                amfEncoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_INPUT_FULL_RANGE_COLOR, true);
                amfEncoder->SetProperty(
                    AMF_VIDEO_ENCODER_HEVC_INPUT_COLOR_PROFILE,
                    AMF_VIDEO_CONVERTER_COLOR_PROFILE_FULL_709
                );
            }
        }

        // No noticable performance difference and should improve subjective quality by allocating
        // more bits to smooth areas
        amfEncoder->SetProperty(
            AMF_VIDEO_ENCODER_HEVC_ENABLE_VBAQ, Settings_Instance()->m_enableVbaq
        );

        // May impact performance but improves quality in high-motion areas
        amfEncoder->SetProperty(
            AMF_VIDEO_ENCODER_HEVC_HIGH_MOTION_QUALITY_BOOST_ENABLE,
            Settings_Instance()->m_enableAmfHmqb
        );

        // Turns Off IDR/I Frames
        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_NUM_GOPS_PER_IDR, 0);
        // Set infinite GOP length
        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_GOP_SIZE, 0);

        // Disable AUD to produce the same stream format as VideoEncoderNVENC.
        // FIXME: This option doesn't work in 22.10.3, but works in versions prior 22.5.1
        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_INSERT_AUD, false);

        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_MAX_NUM_REFRAMES, 0);

        if (m_hasQueryTimeout) {
            amfEncoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_QUERY_TIMEOUT, 1000); // 1s timeout
        }

        ApplyAmfOverrides(amfEncoder, BALVR_CODEC_HEVC);
        break;
    }
    case BALVR_CODEC_AV1: {
        SetAmfUsage(amfEncoder, BALVR_CODEC_AV1);
        switch (Settings_Instance()->m_rateControlMode) {
        case BALVR_CBR:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD,
                AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_CBR
            );
            // Required for CBR to work correctly
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_AV1_FILLER_DATA, Settings_Instance()->m_fillerData
            );
            break;
        case BALVR_VBR:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD,
                AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_LATENCY_CONSTRAINED_VBR
            );
            break;
        }
        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_AV1_FRAMESIZE, ::AMFConstructSize(width, height));
        amfEncoder->SetProperty(
            AMF_VIDEO_ENCODER_AV1_FRAMERATE, ::AMFConstructRate(frameRateIn, 1)
        );

        switch (Settings_Instance()->m_encoderQualityPreset) {
        case BALVR_QUALITY:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET, AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_QUALITY
            );
            break;
        case BALVR_BALANCED:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET, AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_BALANCED
            );
            break;
        case BALVR_SPEED:
        default:
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET, AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_SPEED
            );
            break;
        }

        if (m_use10bit) {
            amfEncoder->SetProperty(AMF_VIDEO_ENCODER_AV1_COLOR_BIT_DEPTH, AMF_COLOR_BIT_DEPTH_10);
            // AV1 has a single Main profile for 8-bit and 10-bit.
            // works fine for both.
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_AV1_PROFILE, AMF_VIDEO_ENCODER_AV1_PROFILE_MAIN
            );
        } else {
            amfEncoder->SetProperty(AMF_VIDEO_ENCODER_AV1_COLOR_BIT_DEPTH, AMF_COLOR_BIT_DEPTH_8);
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_AV1_PROFILE, AMF_VIDEO_ENCODER_AV1_PROFILE_MAIN
            );
        }

        // There is no VBAQ option for AV1. Instead it has CAQ (Content adaptive quantization)
        if (Settings_Instance()->m_enableVbaq) {
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_AV1_AQ_MODE, AMF_VIDEO_ENCODER_AV1_AQ_MODE_CAQ
            );
        } else {
            amfEncoder->SetProperty(
                AMF_VIDEO_ENCODER_AV1_AQ_MODE, AMF_VIDEO_ENCODER_AV1_AQ_MODE_NONE
            );
        }

        amf::AMFCapsPtr caps;
        if (amfEncoder->GetCaps(&caps) == AMF_OK) {
            caps->GetProperty(AMF_VIDEO_ENCODER_AV1_CAP_PRE_ANALYSIS, &m_hasPreAnalysis);
        }

        if (Settings_Instance()->m_enableAmfPreAnalysis) {
            if (!Settings_Instance()->m_useAmfPreproc || Settings_Instance()->m_use10bitEncoder) {
                Warn("Pre-analysis could not be enabled because \"Use preproc\" is not enabled or "
                     "\"Reduce color banding\" is enabled.");
            } else if (m_hasPreAnalysis) {
                Warn("Enabling AV1 pre-analysis. You may experience higher latency when this is "
                     "enabled.");
                amfEncoder->SetProperty(
                    AMF_VIDEO_ENCODER_AV1_PRE_ANALYSIS_ENABLE,
                    Settings_Instance()->m_enableAmfPreAnalysis
                );
            } else {
                Warn("Pre-analysis could not be enabled because your GPU does not support it for "
                     "AV1 encoding.");
            }
        }

        // Enable Full Range
        amfEncoder->SetProperty(
            AMF_VIDEO_ENCODER_AV1_OUTPUT_COLOR_PROFILE, AMF_VIDEO_CONVERTER_COLOR_PROFILE_JPEG
        );

        // May impact performance but improves quality in high-motion areas
        amfEncoder->SetProperty(
            AMF_VIDEO_ENCODER_AV1_HIGH_MOTION_QUALITY_BOOST, Settings_Instance()->m_enableAmfHmqb
        );

        // Set infinite GOP length
        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_AV1_GOP_SIZE, 0);

        amfEncoder->SetProperty(AMF_VIDEO_ENCODER_AV1_MAX_NUM_REFRAMES, 0);

        // AV1 assumed always has support for query timeout.
        m_hasQueryTimeout = true;

        if (m_hasQueryTimeout) {
            amfEncoder->SetProperty(AMF_VIDEO_ENCODER_AV1_QUERY_TIMEOUT, 1000); // 1s timeout
        }

        ApplyAmfOverrides(amfEncoder, BALVR_CODEC_AV1);
        break;
    }
    }

    // Bitrates go in once level, tier and profile are final, so they can be held to this
    // stream's limit.
    UpdateMaxBitrate(amfEncoder, codec);
    SetBitrate(amfEncoder, codec, bitRateIn, frameRateIn, true);

    if (requestSliceOutput) {
        EnableSliceOutput(amfEncoder, codec);
    }

    Debug("Configured %s.\n", pCodec);
    AMF_RESULT initRes = amfEncoder->Init(inputFormat, width, height);
    if (initRes != AMF_OK) {
        throw MakeException("AMF Error %d. amfEncoder->Init", (int)initRes);
    }

    Debug("Initialized %s.\n", pCodec);

    if (m_outputConfig.mode != AmfOutputMode::StreamingSlices) {
        const long long requested = Settings_Instance()->m_amf.slicesPerFrame;
        if (requested > 1 && codec != BALVR_CODEC_AV1) {
            // This GPU did not accept slice output. The frame is still encoded as several
            // slices, and each one is sent as soon as the bitstream is in hand.
            m_outputConfig.mode = AmfOutputMode::PostEncodePacketize;
            m_outputConfig.slicesPerFrame = static_cast<int>(requested);
            Info(
                "AMF packetizing %d slices from each finished frame.\n",
                m_outputConfig.slicesPerFrame
            );
        }
    }

    return amfEncoder;
}

amf::AMFComponentPtr VideoEncoderAMF::MakeConverter(
    amf::AMF_SURFACE_FORMAT inputFormat, int width, int height, amf::AMF_SURFACE_FORMAT outputFormat
) {
    amf::AMFComponentPtr amfConverter;
    AMF_THROW_IF(
        g_AMFFactory.GetFactory()->CreateComponent(m_amfContext, AMFVideoConverter, &amfConverter)
    );

    AMF_THROW_IF(amfConverter->SetProperty(AMF_VIDEO_CONVERTER_MEMORY_TYPE, amf::AMF_MEMORY_DX11));
    AMF_THROW_IF(amfConverter->SetProperty(AMF_VIDEO_CONVERTER_OUTPUT_FORMAT, outputFormat));
    AMF_THROW_IF(amfConverter->SetProperty(
        AMF_VIDEO_CONVERTER_OUTPUT_SIZE, ::AMFConstructSize(width, height)
    ));

    AMF_THROW_IF(amfConverter->Init(inputFormat, width, height));

    Debug("Initialized %s.\n", AMFVideoConverter);
    return amfConverter;
}

amf::AMFComponentPtr
VideoEncoderAMF::MakePreprocessor(amf::AMF_SURFACE_FORMAT inputFormat, int width, int height) {
    amf::AMFComponentPtr amfPreprocessor;
    AMF_THROW_IF(
        g_AMFFactory.GetFactory()->CreateComponent(m_amfContext, AMFPreProcessing, &amfPreprocessor)
    );

    AMF_THROW_IF(amfPreprocessor->SetProperty(
        AMF_PP_ENGINE_TYPE, m_vkCtx ? amf::AMF_MEMORY_VULKAN : amf::AMF_MEMORY_DX11
    ));
    AMF_THROW_IF(amfPreprocessor->SetProperty(
        AMF_PP_ADAPTIVE_FILTER_STRENGTH, Settings_Instance()->m_amfPreProcSigma
    ));
    AMF_THROW_IF(amfPreprocessor->SetProperty(
        AMF_PP_ADAPTIVE_FILTER_SENSITIVITY, Settings_Instance()->m_amfPreProcTor
    ));
    if (Settings_Instance()->m_amf.enableAdaptiveFilter) {
        AMF_THROW_IF(amfPreprocessor->SetProperty(AMF_PP_ADAPTIVE_FILTER_ENABLE, true));
        AMF_THROW_IF(amfPreprocessor->SetProperty(AMF_PP_TARGET_BITRATE, 30'000'000));
        AMF_THROW_IF(amfPreprocessor->SetProperty(
            AMF_PP_FRAME_RATE, ::AMFConstructRate(Settings_Instance()->m_refreshRate, 1)
        ));
    }

    AMF_THROW_IF(amfPreprocessor->Init(inputFormat, width, height));

    Debug("Initialized %s.\n", AMFPreProcessing);
    return amfPreprocessor;
}

void VideoEncoderAMF::Initialize() {
    Debug("Initializing VideoEncoderAMF (%s).\n", m_vkCtx ? "Vulkan" : "DX11");
    AMF_THROW_IF(g_AMFFactory.Init());
    m_factoryInitialized = true;

    AMF_THROW_IF(g_AMFFactory.GetFactory()->CreateContext(&m_amfContext));
    amf::AMF_SURFACE_FORMAT inFormat = m_surfaceFormat;

    if (m_vkCtx) {
        amf::AMFContext1Ptr ctx1(m_amfContext);
        if (!ctx1) {
            throw MakeException("VideoEncoderAMF: AMFContext1 unavailable for Vulkan");
        }
        // Keep AMF's internal compute work off our render/PyroWave queues when the GPU exposes 3+.
        ctx1->SetProperty(
            AMF_CONTEXT_VULKAN_COMPUTE_QUEUE,
            static_cast<amf_int64>(m_vkCtx->AmfComputeQueueIndex())
        );
        m_amfVkDevice = {};
        m_amfVkDevice.cbSizeof = sizeof(m_amfVkDevice);
        m_amfVkDevice.hInstance = m_vkCtx->Instance();
        m_amfVkDevice.hPhysicalDevice = m_vkCtx->PhysicalDevice();
        m_amfVkDevice.hDevice = m_vkCtx->Device();
        AMF_THROW_IF(ctx1->InitVulkan(&m_amfVkDevice));

        m_surfaceFormat = m_use10bit ? amf::AMF_SURFACE_P010 : amf::AMF_SURFACE_NV12;
        inFormat = m_surfaceFormat;
        for (uint32_t i = 0; i < kVkYuvRingSize; ++i) {
            auto& slot = m_vkRing[i];
            AMF_THROW_IF(m_amfContext->AllocSurface(
                amf::AMF_MEMORY_VULKAN, m_surfaceFormat, m_renderWidth, m_renderHeight,
                &slot.surface
            ));
            amf::AMFPlane* plane0 = slot.surface->GetPlaneAt(0);
            auto* view0 = plane0 ? static_cast<amf::AMFVulkanView*>(plane0->GetNative()) : nullptr;
            if (!view0 || !view0->pSurface || view0->pSurface->hImage == VK_NULL_HANDLE) {
                throw MakeException("VideoEncoderAMF: AllocSurface(VULKAN) returned null VkImage");
            }
            // Capture AMF's original AllocSurface semaphore BEFORE WrapExternalMultiplanarYuvImage
            // so ReleaseSurface() always restores it even if wrapping throws.
            slot.amfOrigSem = view0->pSurface->Sync.hSemaphore;
            slot.semState = RingSlotSemState::AmfNative;
            slot.yuv = m_vkCtx->WrapExternalMultiplanarYuvImage(
                view0->pSurface->hImage,
                static_cast<uint32_t>(m_renderWidth),
                static_cast<uint32_t>(m_renderHeight),
                m_use10bit
            );
            slot.fallbackSem[0] = m_vkCtx->CreateBinarySemaphore();
            slot.fallbackSem[1] = m_vkCtx->CreateBinarySemaphore();
            slot.fallbackSignaledMask = 0;
            slot.propState = SurfacePropState::Clean;
        }
        m_vkYuvCursor = 0;

        if (!Settings_Instance()->m_enableHdr && !m_use10bit && Settings_Instance()->m_useAmfPreproc) {
            m_amfComponents.emplace_back(MakePreprocessor(inFormat, m_renderWidth, m_renderHeight));
        }
    } else {
        AMF_THROW_IF(m_amfContext->InitDX11(m_d3dRender->GetDevice()));

        if (Settings_Instance()->m_enableHdr) {
            // Bypass preprocessor and converters for HDR, since it will already be YUV
            ;
        } else if (m_codec != BALVR_CODEC_AV1) {
            // AMF's RGB-to-YCbCr conversions truncate in 8-bit and apply an HDR/studio-range lift on
            // R10G10B10A2 in 10-bit HEVC (scripts/color-probe). Convert here with rounding instead,
            // and hand AMF full-range BT.709 NV12/P010 that its input profile leaves untouched.
            std::vector<uint8_t> quadShader(
                QUAD_SHADER_CSO_PTR, QUAD_SHADER_CSO_PTR + QUAD_SHADER_CSO_LEN
            );
            std::vector<uint8_t> nv12Shader(
                RGB_TO_NV12_CSO_PTR, RGB_TO_NV12_CSO_PTR + RGB_TO_NV12_CSO_LEN
            );
            try {
                m_rgbToNv12 = std::make_unique<RgbToNv12>(
                    m_d3dRender->GetDevice(),
                    quadShader,
                    nv12Shader,
                    m_renderWidth,
                    m_renderHeight,
                    m_use10bit
                );
            } catch (const std::runtime_error& e) {
                throw MakeException("%s", e.what());
            }
            m_surfaceFormat = m_use10bit ? amf::AMF_SURFACE_P010 : amf::AMF_SURFACE_NV12;
            inFormat = m_surfaceFormat;
            if (!m_use10bit && Settings_Instance()->m_useAmfPreproc) {
                m_amfComponents.emplace_back(MakePreprocessor(inFormat, m_renderWidth, m_renderHeight));
            }
        } else if (m_use10bit) {
            inFormat = amf::AMF_SURFACE_R10G10B10A2;
            m_amfComponents.emplace_back(
                MakeConverter(m_surfaceFormat, m_renderWidth, m_renderHeight, inFormat)
            );
        } else if (Settings_Instance()->m_useAmfPreproc) {
            // AV1 is tagged with AMF's JPEG (BT.601) profile, so it keeps AMF's own conversion.
            inFormat = amf::AMF_SURFACE_NV12;
            m_amfComponents.emplace_back(
                MakeConverter(m_surfaceFormat, m_renderWidth, m_renderHeight, inFormat)
            );
            m_amfComponents.emplace_back(MakePreprocessor(inFormat, m_renderWidth, m_renderHeight));
        }
    }
    amf::AMFComponentPtr encoder;
    try {
        encoder = MakeEncoder(
            inFormat, m_renderWidth, m_renderHeight, m_codec, m_refreshRate, m_bitrateInMBits, true
        );
    } catch (const Exception& e) {
        Warn(
            "AMF slice output is not supported (%s). Slices are packetized after the frame is encoded.\n",
            e.what()
        );
        m_outputConfig.ResetToWholeFrame();
        encoder = MakeEncoder(
            inFormat, m_renderWidth, m_renderHeight, m_codec, m_refreshRate, m_bitrateInMBits, false
        );
    }
    m_amfComponents.emplace_back(encoder);

    PrepareCenterRoi(encoder);

    m_pipeline = new AMFPipeline();
    for (int i = 0; i < (int)m_amfComponents.size() - 1; i++) {
        auto* pipe = new AMFSolidPipe(m_amfComponents[i], m_amfComponents[i + 1]);
        if (i + 1 == (int)m_amfComponents.size() - 1) {
            pipe->SetBeforeSubmit([this](amf::AMFData* data) {
                if (!m_frameState.submittedIsIdr) {
                    AttachCenterRoi(data);
                }
            });
        }
        m_pipeline->Connect(pipe);
    }

    m_pipeline->Connect(new AMFPipe(
        m_amfComponents.back(), std::bind(&VideoEncoderAMF::Receive, this, std::placeholders::_1)
    ));

    Debug("Successfully initialized VideoEncoderAMF.\n");
}

void VideoEncoderAMF::Shutdown() {
    Debug("Shutting down VideoEncoderAMF.\n");

    m_centerRoi.reset();
    m_appliedRateControl.reset();

    delete m_pipeline;
    m_pipeline = nullptr;

    for (auto& component : m_amfComponents) {
        component->Terminate();
    }
    m_amfComponents.clear();

    if (m_vkCtx) {
        m_vkCtx->Fn().deviceWaitIdle(m_vkCtx->Device());
        for (uint32_t i = 0; i < kVkYuvRingSize; ++i) {
            auto& slot = m_vkRing[i];
            slot.ReleaseSurface(*m_vkCtx);
            for (int k = 0; k < 2; ++k) {
                if (slot.fallbackSem[k] != VK_NULL_HANDLE) {
                    m_vkCtx->Fn().destroySemaphore(m_vkCtx->Device(), slot.fallbackSem[k], nullptr);
                    slot.fallbackSem[k] = VK_NULL_HANDLE;
                }
            }
            slot.fallbackSignaledMask = 0;
        }
    }
    if (m_amfContext) {
        m_amfContext->Terminate();
        m_amfContext = nullptr;
    }
    if (m_factoryInitialized) {
        g_AMFFactory.Terminate();
        m_factoryInitialized = false;
    }
    Debug("Successfully shutdown VideoEncoderAMF.\n");
}

namespace {

// Some AMD drivers (notably VCN 5.0 / RDNA 4) report CAP_ROI=true while EncodeCore's
// command packer rejects ROI_DATA with AMF_FAIL ("Unexpected QP map type") and permanently
// poisons that encoder instance. Run a one-time throwaway probe per (codec, memoryType) so
// broken ROI drivers are detected before touching the real encoder.
bool ProbeAmfRoiSupport(const amf::AMFContextPtr& ctx, int codec, bool isVulkan) {
    if (!ctx || (codec != BALVR_CODEC_H264 && codec != BALVR_CODEC_HEVC)) {
        return false;
    }
    const int cacheIdx = (codec == BALVR_CODEC_HEVC ? 2 : 0) + (isVulkan ? 1 : 0);
    static std::mutex s_probeMutex;
    static int s_probeResult[4] = { -1, -1, -1, -1 }; // -1=untested, 0=unsupported, 1=supported

    std::lock_guard<std::mutex> lock(s_probeMutex);
    if (s_probeResult[cacheIdx] >= 0) {
        return s_probeResult[cacheIdx] == 1;
    }

    const bool hevc = codec == BALVR_CODEC_HEVC;
    amf::AMFComponentPtr probeEnc;
    if (g_AMFFactory.GetFactory()->CreateComponent(
            ctx, hevc ? AMFVideoEncoder_HEVC : AMFVideoEncoderVCE_AVC, &probeEnc
        )
            != AMF_OK
        || !probeEnc) {
        return true;
    }

    int w = 256;
    int h = 256;
    amf::AMFCapsPtr caps;
    if (probeEnc->GetCaps(&caps) == AMF_OK && caps) {
        amf::AMFIOCapsPtr inCaps;
        if (caps->GetInputCaps(&inCaps) == AMF_OK && inCaps) {
            amf_int32 minW = 0, maxW = 0, minH = 0, maxH = 0;
            inCaps->GetWidthRange(&minW, &maxW);
            inCaps->GetHeightRange(&minH, &maxH);
            if (minW > w) {
                w = ((minW + 63) / 64) * 64;
            }
            if (minH > h) {
                h = ((minH + 63) / 64) * 64;
            }
        }
    }

    if (hevc) {
        probeEnc->SetProperty(
            AMF_VIDEO_ENCODER_HEVC_USAGE, AMF_VIDEO_ENCODER_HEVC_USAGE_ULTRA_LOW_LATENCY
        );
        probeEnc->SetProperty(AMF_VIDEO_ENCODER_HEVC_FRAMESIZE, ::AMFConstructSize(w, h));
        probeEnc->SetProperty(AMF_VIDEO_ENCODER_HEVC_FRAMERATE, ::AMFConstructRate(60, 1));
        probeEnc->SetProperty(AMF_VIDEO_ENCODER_HEVC_COLOR_BIT_DEPTH, AMF_COLOR_BIT_DEPTH_8);
        probeEnc->SetProperty(AMF_VIDEO_ENCODER_HEVC_PROFILE, AMF_VIDEO_ENCODER_HEVC_PROFILE_MAIN);
    } else {
        probeEnc->SetProperty(AMF_VIDEO_ENCODER_USAGE, AMF_VIDEO_ENCODER_USAGE_ULTRA_LOW_LATENCY);
        probeEnc->SetProperty(AMF_VIDEO_ENCODER_FRAMESIZE, ::AMFConstructSize(w, h));
        probeEnc->SetProperty(AMF_VIDEO_ENCODER_FRAMERATE, ::AMFConstructRate(60, 1));
    }

    if (probeEnc->Init(amf::AMF_SURFACE_NV12, w, h) != AMF_OK) {
        probeEnc->Terminate();
        return true;
    }

    const amf::AMF_MEMORY_TYPE memType = isVulkan ? amf::AMF_MEMORY_VULKAN : amf::AMF_MEMORY_DX11;
    amf::AMFSurfacePtr probeSurf;
    if (ctx->AllocSurface(memType, amf::AMF_SURFACE_NV12, w, h, &probeSurf) != AMF_OK
        || !probeSurf) {
        probeEnc->Terminate();
        return true;
    }

    const int block = hevc ? 64 : 16;
    const int cols = (w + block - 1) / block;
    const int rows = (h + block - 1) / block;
    amf::AMFSurfacePtr probeRoi;
    if (ctx->AllocSurface(amf::AMF_MEMORY_HOST, amf::AMF_SURFACE_GRAY32, cols, rows, &probeRoi)
            != AMF_OK
        || !probeRoi) {
        probeEnc->Terminate();
        return true;
    }
    if (amf::AMFPlane* pl = probeRoi->GetPlaneAt(0); pl && pl->GetNative()) {
        std::memset(
            pl->GetNative(),
            0,
            static_cast<size_t>(pl->GetHPitch()) * static_cast<size_t>(rows)
        );
    }
    probeSurf->SetProperty(
        hevc ? AMF_VIDEO_ENCODER_HEVC_ROI_DATA : AMF_VIDEO_ENCODER_ROI_DATA, probeRoi
    );

    const AMF_RESULT subRes = probeEnc->SubmitInput(probeSurf);
    if (subRes == AMF_OK) {
        probeEnc->Drain();
        amf::AMFDataPtr out;
        for (int i = 0; i < 20; ++i) {
            const AMF_RESULT qr = probeEnc->QueryOutput(&out);
            if (qr == AMF_OK || qr == AMF_EOF) {
                break;
            }
            amf_sleep(1);
        }
    }
    probeEnc->Terminate();

    const bool supported = (subRes == AMF_OK);
    s_probeResult[cacheIdx] = supported ? 1 : 0;
    return supported;
}

} // namespace

void VideoEncoderAMF::PrepareCenterRoi(amf::AMFComponentPtr encoder) {
    m_centerRoi.reset();
    const bool foveated = Settings_Instance()->m_enableFoveatedEncoding;
    if (!Settings_Instance()->m_amf.centerBitratePriority
        || (Picture() == EncodedPicture::Flat && !foveated)) {
        return;
    }
    if (m_codec != BALVR_CODEC_H264 && m_codec != BALVR_CODEC_HEVC) {
        return;
    }
    if (m_renderWidth < 16 || m_renderHeight < 16) {
        return;
    }

    const wchar_t* capName = m_codec == BALVR_CODEC_HEVC ? AMF_VIDEO_ENCODER_HEVC_CAP_ROI
                                                        : AMF_VIDEO_ENCODER_CAP_ROI;
    amf_bool supported = false;
    amf::AMFCapsPtr caps;
    if (encoder->GetCaps(&caps) != AMF_OK || caps->GetProperty(capName, &supported) != AMF_OK
        || !supported) {
        Warn("AMF center bitrate map is not supported by this GPU.\n");
        return;
    }
    if (!ProbeAmfRoiSupport(m_amfContext, m_codec, m_vkCtx != nullptr)) {
        Warn(
            "AMF advertised center bitrate map support for %s, but rejected ROI submission; "
            "disabling center bitrate map.\n",
            m_codec == BALVR_CODEC_HEVC ? "HEVC" : "H.264"
        );
        return;
    }

    m_centerRoi.emplace();
    bool written;
    if (Picture() == EncodedPicture::Flat) {
        // A desktop stream moves its map with UpdateCenterRoi once its views are known.
        const uint32_t views[2] = { 1u, 1u };
        const float viewRatio[2] = { 1.0f, 1.0f };
        const CenterRoiTile tile = { { 0.0f, 0.0f }, false };
        written = WriteCenterRoi(viewRatio, views, &tile);
    } else {
        // The configured centers until the first frame's gaze-driven ones arrive.
        written = WriteEyeCenterRoi(Settings_Instance()->m_foveatedEncoding.centerShifts);
    }
    if (!written) {
        m_centerRoi.reset();
        return;
    }
    const uint32_t views[2]
        = { Picture() == EncodedPicture::BothEyes && m_renderWidth >= 2 ? 2u : 1u, 1u };
    const int block = m_codec == BALVR_CODEC_H264 ? 16 : 64;
    const int cols = (m_renderWidth + block - 1) / block;
    const int rows = (m_renderHeight + block - 1) / block;
    Info(
        "AMF center bitrate map on (%s, %dx%d blocks, %s).\n",
        m_codec == BALVR_CODEC_HEVC ? "HEVC" : "H.264",
        cols,
        rows,
        views[0] > 1 ? "both eyes" : "one eye"
    );
}

bool VideoEncoderAMF::WriteCenterRoi(
    const float viewRatio[2], const uint32_t views[2], const CenterRoiTile* tiles
) {
    if (!m_amfContext || !m_centerRoi) {
        return false;
    }
    auto& roi = *m_centerRoi;
    const int block = m_codec == BALVR_CODEC_HEVC ? 64 : 16;
    const int cols = (m_renderWidth + block - 1) / block;
    const int rows = (m_renderHeight + block - 1) / block;

    const bool foveated = Settings_Instance()->m_enableFoveatedEncoding;
    const auto& fov = Settings_Instance()->m_foveatedEncoding;
    const float edgeRatio[2]
        = { foveated ? fov.edgeRatio[0] : 1.0f, foveated ? fov.edgeRatio[1] : 1.0f };
    roi.scratch.resize(static_cast<size_t>(cols) * static_cast<size_t>(rows));
    FillCenterRoiMap(
        m_renderWidth,
        m_renderHeight,
        block,
        fov.centerSize,
        edgeRatio,
        viewRatio,
        views,
        tiles,
        roi.scratch.data(),
        cols
    );
    if (m_fovealInsetDisc.radiusSq > 0.0f && Picture() != EncodedPicture::Flat) {
        HollowCenterRoiInset(
            m_renderWidth,
            m_renderHeight,
            block,
            m_fovealInsetDisc.centerX,
            m_fovealInsetDisc.centerY,
            std::sqrt(m_fovealInsetDisc.radiusSq),
            roi.scratch.data(),
            cols
        );
    }
    // Skip surface allocation and host->GPU re-upload when the coarse block map did not change.
    if (roi.surface && roi.lastCols == cols && roi.lastRows == rows
        && roi.lastValues == roi.scratch) {
        return true;
    }

    // Allocate a fresh host surface on every actual map change: once a frame submits roi.surface
    // to AMF, AMF converts that surface in place to GPU memory (GetNative() becomes the D3D11 or
    // Vulkan resource rather than a host byte pointer) and may still be reading the previous one.
    amf::AMFSurfacePtr roiSurface;
    AMF_RESULT allocRes = m_amfContext->AllocSurface(
        amf::AMF_MEMORY_HOST, amf::AMF_SURFACE_GRAY32, cols, rows, &roiSurface
    );
    if (allocRes != AMF_OK || !roiSurface || roiSurface->GetMemoryType() != amf::AMF_MEMORY_HOST) {
        Warn("AMF center bitrate map allocation failed (%d).\n", (int)allocRes);
        return false;
    }
    amf::AMFPlane* plane = roiSurface->GetPlaneAt(0);
    auto* bytes = plane ? static_cast<unsigned char*>(plane->GetNative()) : nullptr;
    const int pitch = plane ? plane->GetHPitch() : 0;
    const size_t rowBytes = static_cast<size_t>(cols) * sizeof(uint32_t);
    if (!bytes || pitch < static_cast<int>(rowBytes)) {
        Warn("AMF center bitrate map surface is not writable.\n");
        return false;
    }
    for (int r = 0; r < rows; ++r) {
        std::memcpy(
            bytes + static_cast<size_t>(r) * static_cast<size_t>(pitch),
            roi.scratch.data() + static_cast<size_t>(r) * static_cast<size_t>(cols),
            rowBytes
        );
    }
    roi.lastValues = roi.scratch;
    roi.lastCols = cols;
    roi.lastRows = rows;
    roi.surface = roiSurface;
    return true;
}

bool VideoEncoderAMF::WriteEyeCenterRoi(const float shifts[2][2]) {
    if (!m_centerRoi) {
        return false;
    }
    const auto* settings = Settings_Instance();
    // The packed eye fills `viewRatio` of its tile, the rest is alignment padding.
    const float viewRatio[2] = {
        settings->m_enableFoveatedEncoding ? settings->m_foveatedEncoding.viewRatio[0] : 1.0f,
        settings->m_enableFoveatedEncoding ? settings->m_foveatedEncoding.viewRatio[1] : 1.0f,
    };
    // The FFR pass packs the right eye mirrored, and its X shift is in that mirrored space.
    const CenterRoiTile left = { { shifts[0][0], shifts[0][1] }, false };
    const CenterRoiTile right = { { shifts[1][0], shifts[1][1] }, true };
    bool written;
    if (Picture() == EncodedPicture::BothEyes && m_renderWidth >= 2) {
        const uint32_t views[2] = { 2u, 1u };
        const CenterRoiTile tiles[2] = { left, right };
        written = WriteCenterRoi(viewRatio, views, tiles);
    } else {
        const uint32_t views[2] = { 1u, 1u };
        written = WriteCenterRoi(viewRatio, views, EyeIndex() == 1 ? &right : &left);
    }
    if (written) {
        std::memcpy(m_centerRoi->eyeShifts, shifts, sizeof(m_centerRoi->eyeShifts));
        m_centerRoi->insetDisc = m_fovealInsetDisc;
    }
    return written;
}

void VideoEncoderAMF::UpdateCenterRoi(
    const float viewRatio[2], const float centerShift[2], const uint32_t views[2]
) {
    if (!m_centerRoi) {
        return;
    }
    const uint32_t count = (views[0] ? views[0] : 1u) * (views[1] ? views[1] : 1u);
    const std::vector<CenterRoiTile> tiles(
        count, CenterRoiTile { { centerShift[0], centerShift[1] }, false }
    );
    WriteCenterRoi(viewRatio, views, tiles.data());
}

void VideoEncoderAMF::UpdateEyeCenterRoi(const float shifts[2][2]) {
    if (!m_centerRoi || Picture() == EncodedPicture::Flat) {
        return;
    }
    const auto& roi = *m_centerRoi;
    const bool shiftsUnchanged = Picture() == EncodedPicture::OneEye
        ? (shifts[EyeIndex()][0] == roi.eyeShifts[EyeIndex()][0]
           && shifts[EyeIndex()][1] == roi.eyeShifts[EyeIndex()][1])
        : (std::memcmp(shifts, roi.eyeShifts, sizeof(roi.eyeShifts)) == 0);
    const bool insetUnchanged = m_fovealInsetDisc.centerX == roi.insetDisc.centerX
        && m_fovealInsetDisc.centerY == roi.insetDisc.centerY
        && m_fovealInsetDisc.radiusSq == roi.insetDisc.radiusSq;
    if (shiftsUnchanged && insetUnchanged) {
        return;
    }
    WriteEyeCenterRoi(shifts);
}

void VideoEncoderAMF::AttachCenterRoi(amf::AMFData* data) {
    if (!m_centerRoi || !m_centerRoi->surface || !data) {
        return;
    }
    const wchar_t* name = m_codec == BALVR_CODEC_HEVC ? AMF_VIDEO_ENCODER_HEVC_ROI_DATA
                                                     : AMF_VIDEO_ENCODER_ROI_DATA;
    data->SetProperty(name, m_centerRoi->surface);
}

void VideoEncoderAMF::SetFovealInsetRect(uint32_t originX, uint32_t originY, uint32_t size) {
    if (size == 0) {
        m_fovealInsetDisc = {};
        return;
    }
    const float halfSize = 0.5f * static_cast<float>(size);
    // Conservative inner core (50% of radius, matching default edge_fade = 0.5 where PyroWave
    // 4:4:4 is 100% opaque on the headset so skipping luma search produces zero seam).
    const float opaqueRadius = 0.5f * halfSize;
    m_fovealInsetDisc = {
        static_cast<float>(originX) + halfSize,
        static_cast<float>(originY) + halfSize,
        opaqueRadius * opaqueRadius,
    };
}

void VideoEncoderAMF::Transmit(
    ID3D11Texture2D* pTexture, uint64_t presentationTime, uint64_t targetTimestampNs, bool insertIDR
) {
    Submit(pTexture, presentationTime, targetTimestampNs, insertIDR);
    Finish();
}

void VideoEncoderAMF::ApplyDynamicBitrate() {
    auto params = GetDynamicEncoderParams();
    if (params.updated && std::isfinite(params.framerate) && params.framerate > 0) {
        const auto scaledBitrate = [&](amf_int64 bitrate) {
            const double scaled = double(bitrate) * m_refreshRate / params.framerate;
            return scaled >= double(INT64_MAX) ? amf_int64(INT64_MAX) : amf_int64(scaled);
        };
        amf_int64 bitRateIn = scaledBitrate(params.bitrate_bps);
        // The bitrate is for the whole frame. One eye of a per-eye pair carries one of its two
        // pictures, so it gets half.
        if (Picture() == EncodedPicture::OneEye) {
            bitRateIn /= 2;
        }

        // The limits are per second, and the target is spread over m_refreshRate frames. A stream
        // encoding fewer frames gets a larger target, so its limit grows by the same factor, up to
        // what the GPU accepts.
        m_bitrateLimit = m_maxBitrate;
        if (m_maxBitrate > 0 && params.framerate > 0.f && params.framerate < m_refreshRate) {
            m_bitrateLimit = scaledBitrate(m_maxBitrate);
            if (m_encoderMaxBitrate > 0) {
                m_bitrateLimit = (std::min)(m_bitrateLimit, m_encoderMaxBitrate);
            }
        }
        if (m_bitrateLimit > 0 && bitRateIn > m_bitrateLimit
            && bitRateIn - m_bitrateLimit > m_bitrateLimit / 100) {
            // Within 1% is rounding of a request at the limit, clamp without warning.
            Warn(
                "Requested %lld Mbps exceeds this stream's %lld Mbps limit; clamping\n",
                (long long)(bitRateIn / 1'000'000),
                (long long)(m_bitrateLimit / 1'000'000)
            );
        }
        if (SetBitrate(m_amfComponents.back(), m_codec, bitRateIn, m_refreshRate, false)
            && Settings_Instance()->m_amdBitrateCorruptionFix) {
            RequestIDR();
        }
    }
}

void VideoEncoderAMF::Submit(
    ID3D11Texture2D* pTexture, uint64_t presentationTime, uint64_t targetTimestampNs, bool insertIDR
) {
    (void)presentationTime;
    m_frameState.ResetToIdle();
    ++m_outputReport.submissions;
    amf::AMFSurfacePtr surface;
    // Surface is cached by AMF.

    ApplyDynamicBitrate();

    AMF_THROW_IF(m_amfContext->AllocSurface(
        amf::AMF_MEMORY_DX11, m_surfaceFormat, m_renderWidth, m_renderHeight, &surface
    ));
    // Omit ROI on IDR frames: AMF HEVC ROI disables CTU-level VBV clamping and inflates
    // recovery IDRs 4x (~600 KB vs ~140 KB), which can immediately re-saturate the decoder.
    if (!insertIDR && m_amfComponents.size() == 1) {
        AttachCenterRoi(surface);
    }
    ID3D11Texture2D* textureDX11 = (ID3D11Texture2D*)surface->GetPlaneAt(0)->GetNative(
    ); // no reference counting - do not Release()
    auto* context = m_d3dRender->GetContext();
    if (m_rgbToNv12) {
        m_rgbToNv12->Convert(context, pTexture, m_fovealInsetDisc);
        // AMF may pad its surfaces, so copy only the picture.
        const D3D11_BOX picture = { 0, 0, 0, (UINT)m_renderWidth, (UINT)m_renderHeight, 1 };
        context->CopySubresourceRegion(textureDX11, 0, 0, 0, 0, m_rgbToNv12->Output(), 0, &picture);
    } else {
        context->CopyResource(textureDX11, pTexture);
    }

    amf_pts start_time = amf_high_precision_clock();
    surface->SetProperty(START_TIME_PROPERTY, start_time);
    surface->SetProperty(FRAME_INDEX_PROPERTY, targetTimestampNs);

    ApplyFrameProperties(surface, insertIDR);

    m_frameState.BeginSubmit(targetTimestampNs, insertIDR);

    AMF_RESULT submitRes = m_amfComponents.front()->SubmitInput(surface);
    if (submitRes == AMF_INPUT_FULL) {
        ++m_outputReport.inputFull;
    }
    if (submitRes != AMF_OK && submitRes != AMF_INPUT_FULL) {
        ++m_outputReport.inputErrors;
        Warn("AMF SubmitInput failed (%d).\n", (int)submitRes);
        m_frameState.ResetToIdle();
        RequestIDR();
        ReportOutputTiming();
        return;
    }
}

bool VideoEncoderAMF::ReallocateVkRingSlot(uint32_t slotIdx) {
    if (!m_vkCtx || !m_amfContext || slotIdx >= kVkYuvRingSize) {
        return false;
    }
    m_vkCtx->Fn().deviceWaitIdle(m_vkCtx->Device());
    auto& slot = m_vkRing[slotIdx];
    slot.ReleaseSurface(*m_vkCtx);
    // Recreate any fallback semaphore that was detached or left signaled before reusing the slot.
    for (int k = 0; k < 2; ++k) {
        if (slot.fallbackSem[k] == VK_NULL_HANDLE
            || (slot.fallbackSignaledMask & (1u << k)) != 0) {
            if (slot.fallbackSem[k] != VK_NULL_HANDLE) {
                m_vkCtx->Fn().destroySemaphore(m_vkCtx->Device(), slot.fallbackSem[k], nullptr);
            }
            slot.fallbackSem[k] = m_vkCtx->CreateBinarySemaphore();
            slot.fallbackSignaledMask &= ~uint8_t(1u << k);
        }
    }

    AMF_RESULT res = m_amfContext->AllocSurface(
        amf::AMF_MEMORY_VULKAN, m_surfaceFormat, m_renderWidth, m_renderHeight,
        &slot.surface
    );
    if (res != AMF_OK || !slot.surface
        || slot.surface->GetMemoryType() != amf::AMF_MEMORY_VULKAN) {
        Warn("AMF Vulkan: failed to reallocate ring slot %u (%d).\n", slotIdx, (int)res);
        slot.surface = nullptr;
        return false;
    }
    amf::AMFPlane* plane0 = slot.surface->GetPlaneAt(0);
    auto* view0 = plane0 ? static_cast<amf::AMFVulkanView*>(plane0->GetNative()) : nullptr;
    if (!view0 || !view0->pSurface || view0->pSurface->hImage == VK_NULL_HANDLE) {
        slot.surface = nullptr;
        return false;
    }
    slot.amfOrigSem = view0->pSurface->Sync.hSemaphore;
    slot.semState = RingSlotSemState::AmfNative;
    try {
        slot.yuv = m_vkCtx->WrapExternalMultiplanarYuvImage(
            view0->pSurface->hImage,
            static_cast<uint32_t>(m_renderWidth),
            static_cast<uint32_t>(m_renderHeight),
            m_use10bit
        );
    } catch (const std::exception& e) {
        Warn("AMF Vulkan: failed to re-wrap ring slot %u (%s).\n", slotIdx, e.what());
        slot.ReleaseSurface(*m_vkCtx);
        return false;
    }
    return true;
}

void VideoEncoderAMF::SubmitVulkan(
    balvr::vk::VkFrameRenderer& renderer,
    int srcOffsetX,
    uint64_t waitRenderValue,
    uint64_t presentationTime,
    uint64_t targetTimestampNs,
    bool insertIDR
) {
    (void)presentationTime;
    m_frameState.ResetToIdle();
    ++m_outputReport.submissions;
    if (!m_vkCtx || !m_amfContext) {
        return;
    }

    ApplyDynamicBitrate();

    const uint32_t slotIdx = m_vkYuvCursor++ % kVkYuvRingSize;
    auto& slot = m_vkRing[slotIdx];
    // A failed SubmitInput can leave an AMFSurface converted to AMF's internal PAL memory
    // type instead of AMF_MEMORY_VULKAN; never cast its plane native pointer to AMFVulkanView*.
    if (!slot.surface || slot.surface->GetMemoryType() != amf::AMF_MEMORY_VULKAN) {
        if (!ReallocateVkRingSlot(slotIdx)) {
            return;
        }
    }
    amf::AMFSurfacePtr surface = slot.surface;
    const auto& yuv = slot.yuv;
    amf::AMFPlane* plane0 = surface->GetPlaneAt(0);
    auto* view0 = plane0 ? static_cast<amf::AMFVulkanView*>(plane0->GetNative()) : nullptr;
    amf::AMFVulkanSurface* ps = view0 ? view0->pSurface : nullptr;
    if (!ps) {
        return;
    }

    // Prefer AMF's own AllocSurface semaphore (AMF waits on it directly in VCN and resets
    // bSubmitted=false upon completion). Fall back to our ping-pong pair only if missing or left
    // signaled by a driver.
    VkSemaphore waitAmfDoneSem = VK_NULL_HANDLE;
    VkSemaphore readySem = VK_NULL_HANDLE;
    RingSlotSemState nextSemState = RingSlotSemState::AmfNative;
    uint8_t nextSignaledBit = 0;
    if (ps->Sync.hSemaphore != VK_NULL_HANDLE && !ps->Sync.bSubmitted) {
        readySem = ps->Sync.hSemaphore;
        nextSemState = slot.semState == RingSlotSemState::Uncaptured
            ? RingSlotSemState::AmfNative
            : slot.semState;
    } else {
        static bool loggedFallback = false;
        if (!loggedFallback) {
            loggedFallback = true;
            Warn(
                "AMF Vulkan eye %d: ring slot %u semaphore fallback (hSem=%p bSubmitted=%d)\n",
                EyeIndex(),
                slotIdx,
                (void*)ps->Sync.hSemaphore,
                ps->Sync.bSubmitted ? 1 : 0
            );
        }
        uint32_t nextIdx = (slot.semState == RingSlotSemState::Fallback1) ? 1u : 0u;
        if (ps->Sync.bSubmitted && ps->Sync.hSemaphore != VK_NULL_HANDLE) {
            waitAmfDoneSem = ps->Sync.hSemaphore;
            nextIdx = (slot.semState == RingSlotSemState::Fallback0) ? 1u : 0u;
        }
        readySem = slot.fallbackSem[nextIdx];
        nextSemState = nextIdx == 0 ? RingSlotSemState::Fallback0 : RingSlotSemState::Fallback1;
        nextSignaledBit = uint8_t(1u << nextIdx);
    }

    const balvr::vk::VkInsetDisc insetDisc{
        m_fovealInsetDisc.centerX,
        m_fovealInsetDisc.centerY,
        m_fovealInsetDisc.radiusSq,
    };
    if (!renderer.ConvertToYuv(
            yuv, srcOffsetX, insetDisc, waitRenderValue, readySem, 0, waitAmfDoneSem
        )) {
        ++m_outputReport.inputErrors;
        Warn("AMF Vulkan: ConvertToYuv failed.\n");
        RequestIDR();
        return;
    }

    slot.semState = nextSemState;
    if (nextSignaledBit != 0) {
        slot.fallbackSignaledMask |= nextSignaledBit;
    }
    ps->Sync.hSemaphore = readySem;
    ps->eCurrentLayout = VK_IMAGE_LAYOUT_GENERAL;
    ps->Sync.bSubmitted = true;

    // Only wipe AMFSurface properties when this ring slot carries stale IDR flags or stale
    // ROI_DATA that must not be sent on this frame. Routine P-frames overwrite START_TIME,
    // FRAME_INDEX, and ROI_DATA in place without tearing down AMF's internal property map.
    const bool attachRoi = !insertIDR && m_amfComponents.size() == 1 && m_centerRoi && m_centerRoi->surface;
    if (slot.propState == SurfacePropState::HasIdr
        || (slot.propState == SurfacePropState::HasRoi && !attachRoi)) {
        surface->Clear();
        slot.propState = SurfacePropState::Clean;
    }
    // Omit ROI on IDR frames: AMF HEVC ROI disables CTU-level VBV clamping and inflates
    // recovery IDRs 4x (~600 KB vs ~140 KB), which can immediately re-saturate the decoder.
    if (attachRoi) {
        AttachCenterRoi(surface);
        slot.propState = SurfacePropState::HasRoi;
    }

    amf_pts start_time = amf_high_precision_clock();
    surface->SetProperty(START_TIME_PROPERTY, start_time);
    surface->SetProperty(FRAME_INDEX_PROPERTY, targetTimestampNs);

    ApplyFrameProperties(surface, insertIDR);
    if (insertIDR) {
        slot.propState = SurfacePropState::HasIdr;
    }

    m_frameState.BeginSubmit(targetTimestampNs, insertIDR);

    AMF_RESULT submitRes = m_amfComponents.front()->SubmitInput(surface);
    if (submitRes == AMF_INPUT_FULL) {
        ++m_outputReport.inputFull;
    }
    if (submitRes != AMF_OK && submitRes != AMF_INPUT_FULL) {
        ++m_outputReport.inputErrors;
        Warn("AMF Vulkan SubmitInput failed (%d).\n", (int)submitRes);
        m_frameState.ResetToIdle();
        RequestIDR();
        ReportOutputTiming();
        return;
    }
}

void VideoEncoderAMF::Finish() {
    if (m_frameState.phase == FrameDrainPhase::Idle) {
        return;
    }
    if (m_outputConfig.mode == AmfOutputMode::StreamingSlices) {
        // The converter still produces one surface. The encoder is drained below, one slice at a
        // time, so slice 0 is on the wire while slice 1 is still encoding.
        m_pipeline->RunUpstream();
        DrainEncoder();
    } else {
        m_pipeline->Run();
    }
    if (!m_frameState.receivedCurrentFrame) {
        ++m_outputReport.finishesWithoutCurrent;
    }
    m_frameState.ResetToIdle();
    ReportOutputTiming();
}

void VideoEncoderAMF::ReportOutputTiming() {
    auto& report = m_outputReport;
    const auto now = amf_high_precision_clock();
    const double elapsedS = double(now - report.start) / AMF_SECOND;
    if (elapsedS < 5.0) {
        return;
    }
    Info(
        "AMF output eye %d over %.1f s: %u submissions, %u input-full, %u input-errors; "
        "%u completed, %u older, %u newer, %u missing timestamp; "
        "%u Finish calls without current output; %u closed early, slice types %s. "
        "Input-to-output %.2f ms avg / %.2f ms max "
        "(%u samples). Last mismatched input/output timestamp %llu/%llu ns.\n",
        EyeIndex(),
        elapsedS,
        report.submissions,
        report.inputFull,
        report.inputErrors,
        report.completed,
        report.older,
        report.newer,
        report.missingTimestamp,
        report.finishesWithoutCurrent,
        report.closedEarly,
        m_outputConfig.mode != AmfOutputMode::StreamingSlices
            ? "off"
            : (m_outputConfig.UsesDriverBufferType() ? "reported" : "missing"),
        report.latencySamples ? report.latencySumMs / report.latencySamples : 0.0,
        report.latencyMaxMs,
        report.latencySamples,
        (unsigned long long)report.lastMismatchInput,
        (unsigned long long)report.lastMismatchOutput
    );
    report = OutputReport {};
}

static bool IsVclNal(int codec, unsigned char nalHeader) {
    if (codec == BALVR_CODEC_H264) {
        unsigned int nalType = nalHeader & 0x1F;
        return nalType == 1 || nalType == 5;
    }
    if (codec == BALVR_CODEC_HEVC) {
        unsigned int nalType = (nalHeader >> 1) & 0x3F;
        return nalType <= 31;
    }
    return false;
}

// Uses memchr (AVX2-vectorized on MSVC) to locate the next Annex-B 3-byte (00 00 01) or 4-byte
// (00 00 00 01) start code at or after `start` that is followed by at least one NAL header byte.
// Returns the start-code offset (and sets `outPrefix` to 3 or 4), or `len` if none is found.
static int FindAnnexBStartCode(const unsigned char* buf, int len, int start, int& outPrefix) {
    int search = start + 2;
    const int limit = len - 1; // need at least 1 byte after 0x01 for NAL header
    while (search < limit) {
        const auto* hit = static_cast<const unsigned char*>(
            std::memchr(buf + search, 0x01, static_cast<size_t>(limit - search))
        );
        if (!hit) {
            break;
        }
        const int k = static_cast<int>(hit - buf);
        if (buf[k - 1] == 0 && buf[k - 2] == 0) {
            if (k >= start + 3 && buf[k - 3] == 0) {
                outPrefix = 4;
                return k - 3;
            }
            outPrefix = 3;
            return k - 2;
        }
        search = k + 1;
    }
    outPrefix = 0;
    return len;
}

static int CountVclNals(int codec, const unsigned char* buf, int len) {
    int count = 0;
    int pos = 0;
    while (pos + 3 < len) {
        int prefix = 0;
        const int sc = FindAnnexBStartCode(buf, len, pos, prefix);
        if (prefix == 0) {
            break;
        }
        const int payload = sc + prefix;
        if (payload < len && IsVclNal(codec, buf[payload])) {
            count++;
        }
        pos = payload + 1;
    }
    return count;
}

void VideoEncoderAMF::EnableSliceOutput(const amf::AMFComponentPtr& encoder, int codec) {
    m_outputConfig.ResetToWholeFrame();

    long long requested = Settings_Instance()->m_amf.slicesPerFrame;
    if (requested <= 1 || codec == BALVR_CODEC_AV1) {
        return;
    }
    // One slice needs at least one macroblock row (H.264) or CTB row (HEVC).
    const int row = codec == BALVR_CODEC_HEVC ? 64 : 16;
    const int maxSlices = (m_renderHeight + row - 1) / row;
    if (maxSlices > 1 && requested > maxSlices) {
        Warn(
            "AMF slices per frame %lld exceeds %d rows. Clamping.\n", requested, maxSlices
        );
        requested = maxSlices;
    }
    if (requested <= 1) {
        return;
    }

    const wchar_t* capName = codec == BALVR_CODEC_H264
        ? AMF_VIDEO_ENCODER_CAP_SUPPORT_SLICE_OUTPUT
        : AMF_VIDEO_ENCODER_HEVC_CAP_SUPPORT_SLICE_OUTPUT;
    const wchar_t* modeName = codec == BALVR_CODEC_H264 ? AMF_VIDEO_ENCODER_OUTPUT_MODE
                                                       : AMF_VIDEO_ENCODER_HEVC_OUTPUT_MODE;
    const amf_int64 sliceMode = codec == BALVR_CODEC_H264
        ? static_cast<amf_int64>(AMF_VIDEO_ENCODER_OUTPUT_MODE_SLICE)
        : static_cast<amf_int64>(AMF_VIDEO_ENCODER_HEVC_OUTPUT_MODE_SLICE);

    // For H.264 the cap is often false until the encoder is initialized, including on Navi 1,
    // so SetProperty is the real check and a failed init falls back below.
    amf_int64 capInt = -1;
    amf::AMFCapsPtr caps;
    if (encoder->GetCaps(&caps) == AMF_OK && caps != nullptr) {
        if (caps->GetProperty(capName, &capInt) == AMF_OK) {
            Info("AMF slice-output capability reported as %lld.\n", (long long)capInt);
        }
    }
    // HEVC is not: on Navi 1 (RX 5700 XT) the slice output mode with more than one slice per
    // frame initializes fine but never produces output, and each QueryOutput blocks for about
    // 5 s despite the zero query timeout, so no frame ever reaches the client. HEVC slice output
    // is used only where the cap advertises it; otherwise MakeEncoder packetizes the slices of
    // each finished frame.
    if (codec == BALVR_CODEC_HEVC && capInt <= 0) {
        Info("AMF HEVC slice output is not advertised by this GPU.\n");
        return;
    }

    AMF_RESULT res = encoder->SetProperty(modeName, sliceMode);
    if (res != AMF_OK) {
        Warn("AMF sliced encoding could not be enabled (%d). Sending whole frames.\n", (int)res);
        return;
    }
    // Usage presets can leave the encoder holding a full frame. Low-latency mode is what makes
    // QueryOutput return each slice while the rows below it are still encoding.
    if (codec == BALVR_CODEC_H264) {
        encoder->SetProperty(AMF_VIDEO_ENCODER_LOWLATENCY_MODE, true);
    } else {
        encoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_LOWLATENCY_MODE, true);
    }
    // 0 is AMF's default and means QueryOutput does not block. Setting it on a GPU that does
    // not advertise the property makes Init return AMF_INVALID_ARG.
    if (m_hasQueryTimeout) {
        if (codec == BALVR_CODEC_H264) {
            encoder->SetProperty(AMF_VIDEO_ENCODER_QUERY_TIMEOUT, static_cast<amf_int64>(0));
        } else {
            encoder->SetProperty(AMF_VIDEO_ENCODER_HEVC_QUERY_TIMEOUT, static_cast<amf_int64>(0));
        }
    }

    m_outputConfig.mode = AmfOutputMode::StreamingSlices;
    m_outputConfig.slicesPerFrame = static_cast<int>(requested);
    m_outputConfig.boundaryMode = SliceBoundaryMode::Detecting;
    Info("AMF sliced encoding enabled: %d slices per frame.\n", m_outputConfig.slicesPerFrame);
}

void VideoEncoderAMF::DrainEncoder() {
    amf::AMFComponentPtr encoder = m_amfComponents.back();
    const auto frameStart = amf_high_precision_clock();
    auto lastData = frameStart;
    while (m_frameState.phase != FrameDrainPhase::Complete
           && amf_high_precision_clock() - frameStart < AMF_SECOND) {
        amf::AMFDataPtr data;
        AMF_RESULT res = encoder->QueryOutput(&data);
        if (res == AMF_OK && data != nullptr) {
            Receive(data);
            lastData = amf_high_precision_clock();
            continue;
        }
        const auto idle = amf_high_precision_clock() - lastData;
        // No OutputBufferType from this driver. If NALs have stopped arriving, the frame is
        // done even when the VCL count does not match the requested slice count.
        if (!m_outputConfig.UsesDriverBufferType()
            && m_frameState.phase == FrameDrainPhase::AssemblingSlices
            && idle >= 30 * AMF_MILLISECOND) {
            if (!m_outputConfig.HasLoggedFirstFrame()) {
                Info(
                    "AMF slice output stopped at %d/%d buffers. Closing the frame.\n",
                    m_frameState.buffersSeen,
                    m_outputConfig.slicesPerFrame
                );
            }
            static unsigned char marker = 0;
            VideoSend(
                m_frameState.assemblingTimestampNs,
                &marker,
                0,
                m_frameState.outputIsIdr,
                true,
                (unsigned char)EyeIndex()
            );
            m_frameState.CompleteFrame();
            ++m_outputReport.closedEarly;
            // The headset gets this picture without its missing slices and fills them from the
            // last one. Nothing on the way notices, so only a key frame repairs it.
            RequestIDR();
            return;
        }
        m_pipeline->WaitShort(idle < 30 * AMF_MILLISECOND ? 200 : 500);
    }
    if (m_frameState.phase != FrameDrainPhase::Complete) {
        Warn(
            "AMF sliced encoding timed out with %d/%d slices. Flushing the encoder.\n",
            m_frameState.slicesSeen,
            m_outputConfig.slicesPerFrame
        );
        encoder->Flush();
        m_frameState.CompleteFrame();
        RequestIDR();
    }
}

static void SendAnnexBAsSlices(
    int codec,
    unsigned char* buf,
    int len,
    uint64_t timestamp,
    bool isIdr,
    int wantSlices,
    int eyeIndex
) {
    if (wantSlices <= 1 || len < 4) {
        ParseFrameNals(codec, buf, len, timestamp, isIdr, true, eyeIndex);
        return;
    }

    struct Nal {
        int start;
        int size;
        bool vcl;
    };
    Nal nals[64];
    int nalCount = 0;
    int vclCount = 0;
    int curPrefix = 0;
    int i = FindAnnexBStartCode(buf, len, 0, curPrefix);
    while (curPrefix != 0) {
        if (nalCount == 64) {
            ParseFrameNals(codec, buf, len, timestamp, isIdr, true, eyeIndex);
            return;
        }
        const int payload = i + curPrefix;
        int nextPrefix = 0;
        const int next = FindAnnexBStartCode(buf, len, payload, nextPrefix);
        const bool vcl = payload < len && IsVclNal(codec, buf[payload]);
        nals[nalCount++] = Nal { i, next - i, vcl };
        if (vcl) {
            vclCount++;
        }
        i = next;
        curPrefix = nextPrefix;
    }
    if (vclCount <= 1) {
        static bool loggedSingle = false;
        if (!loggedSingle) {
            loggedSingle = true;
            Warn("AMF frame contained %d slice. Sending it whole.\n", vclCount);
        }
        ParseFrameNals(codec, buf, len, timestamp, isIdr, true, eyeIndex);
        return;
    }

    static bool loggedSplit = false;
    if (!loggedSplit) {
        loggedSplit = true;
        Warn("AMF sent a frame as %d slice packets.\n", vclCount);
    }

    int chunkStart = nals[0].start;
    for (int idx = 0; idx < nalCount; ++idx) {
        if (!nals[idx].vcl) {
            continue;
        }
        const bool last = --vclCount == 0;
        const int chunkEnd = last ? len : nals[idx].start + nals[idx].size;
        ParseFrameNals(
            codec, buf + chunkStart, chunkEnd - chunkStart, timestamp, isIdr, last, eyeIndex
        );
        chunkStart = chunkEnd;
    }
}

void VideoEncoderAMF::Receive(AMFDataPtr data) {
    amf_pts start_time = 0;
    uint64_t targetTimestampNs = m_frameState.submittedTimestampNs;
    data->GetProperty(START_TIME_PROPERTY, &start_time);
    uint64_t fromBuffer = 0;
    const bool hasTimestamp
        = data->GetProperty(FRAME_INDEX_PROPERTY, &fromBuffer) == AMF_OK && fromBuffer != 0;
    if (hasTimestamp) {
        targetTimestampNs = fromBuffer;
    }

    amf::AMFBufferPtr buffer(data);
    if (buffer == nullptr) {
        Warn("AMF encoder output was not a bitstream buffer.\n");
        m_frameState.CompleteFrame();
        return;
    }

    char* p = reinterpret_cast<char*>(buffer->GetNative());
    int length = static_cast<int>(buffer->GetSize());
    if (p == nullptr || length <= 0) {
        return;
    }

    uint64_t type = 0;
    bool isIdr = false;
    if (m_codec == BALVR_CODEC_AV1) {
        isIdr = data->GetProperty(AMF_VIDEO_ENCODER_AV1_OUTPUT_FRAME_TYPE, &type) == AMF_OK
            && type == AMF_VIDEO_ENCODER_AV1_OUTPUT_FRAME_TYPE_KEY;
    } else if (m_codec == BALVR_CODEC_H264) {
        if (data->GetProperty(AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE, &type) == AMF_OK) {
            isIdr = type == AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE_IDR;
        }
    } else if (data->GetProperty(AMF_VIDEO_ENCODER_HEVC_OUTPUT_DATA_TYPE, &type) == AMF_OK) {
        isIdr = type == AMF_VIDEO_ENCODER_HEVC_OUTPUT_DATA_TYPE_IDR;
    }

    bool frameComplete = true;
    uint64_t sendTimestampNs = targetTimestampNs;
    if (m_outputConfig.mode == AmfOutputMode::StreamingSlices) {
        if (m_frameState.buffersSeen == 0) {
            m_frameState.assemblingTimestampNs = targetTimestampNs;
            m_frameState.outputIsIdr = isIdr;
        } else if (isIdr) {
            m_frameState.outputIsIdr = true;
        }
        sendTimestampNs = m_frameState.assemblingTimestampNs;
        m_frameState.buffersSeen++;
        m_frameState.phase = FrameDrainPhase::AssemblingSlices;

        amf_int64 bufferType = -1;
        const wchar_t* typeProp = m_codec == BALVR_CODEC_H264
            ? AMF_VIDEO_ENCODER_OUTPUT_BUFFER_TYPE
            : AMF_VIDEO_ENCODER_HEVC_OUTPUT_BUFFER_TYPE;
        // H.264 and HEVC use the same values: frame 0, slice 1, last slice 2.
        const bool gotType = data->GetProperty(typeProp, &bufferType) == AMF_OK;
        if (gotType) {
            if (m_outputConfig.boundaryMode == SliceBoundaryMode::Detecting
                || m_outputConfig.boundaryMode == SliceBoundaryMode::VclCountFallbackFirstFrame) {
                m_outputConfig.boundaryMode = SliceBoundaryMode::DriverBufferTypeFirstFrame;
            } else if (m_outputConfig.boundaryMode == SliceBoundaryMode::VclCountFallback) {
                m_outputConfig.boundaryMode = SliceBoundaryMode::DriverBufferType;
            }
        } else if (m_outputConfig.boundaryMode == SliceBoundaryMode::Detecting) {
            m_outputConfig.boundaryMode = SliceBoundaryMode::VclCountFallbackFirstFrame;
        }

        if (m_outputConfig.boundaryMode == SliceBoundaryMode::DriverBufferType && gotType) {
            isIdr = m_frameState.outputIsIdr;
            frameComplete = bufferType == AMF_VIDEO_ENCODER_OUTPUT_BUFFER_TYPE_SLICE_LAST
                || bufferType == AMF_VIDEO_ENCODER_OUTPUT_BUFFER_TYPE_FRAME;
        } else {
            int vcl = CountVclNals(m_codec, reinterpret_cast<unsigned char*>(p), length);
            isIdr = m_frameState.outputIsIdr;
            m_frameState.slicesSeen += vcl;
            if (gotType) {
                frameComplete = bufferType == AMF_VIDEO_ENCODER_OUTPUT_BUFFER_TYPE_SLICE_LAST
                    || bufferType == AMF_VIDEO_ENCODER_OUTPUT_BUFFER_TYPE_FRAME
                    || (m_frameState.slicesSeen >= m_outputConfig.slicesPerFrame
                        && m_frameState.slicesSeen > 0);
            } else {
                frameComplete = m_frameState.slicesSeen >= m_outputConfig.slicesPerFrame
                    && m_frameState.slicesSeen > 0;
            }
            if (!m_outputConfig.HasLoggedFirstFrame()) {
                Info(
                    "AMF slice buffer: %d bytes, type %lld, %d slice NALs, %d/%d, complete=%d\n",
                    length,
                    (long long)bufferType,
                    vcl,
                    m_frameState.slicesSeen,
                    m_outputConfig.slicesPerFrame,
                    frameComplete ? 1 : 0
                );
                if (frameComplete) {
                    m_outputConfig.MarkFirstFrameLogged();
                }
            }
        }
    }
    if (frameComplete) {
        auto& report = m_outputReport;
        ++report.completed;
        if (!hasTimestamp) {
            ++report.missingTimestamp;
        } else if (fromBuffer == m_frameState.submittedTimestampNs) {
            m_frameState.receivedCurrentFrame = true;
        } else {
            if (fromBuffer < m_frameState.submittedTimestampNs) {
                ++report.older;
            } else {
                ++report.newer;
            }
            report.lastMismatchInput = m_frameState.submittedTimestampNs;
            report.lastMismatchOutput = fromBuffer;
        }
        const auto now = amf_high_precision_clock();
        if (start_time > 0 && now >= start_time) {
            const double latencyMs = double(now - start_time) / (AMF_SECOND / 1000);
            ++report.latencySamples;
            report.latencySumMs += latencyMs;
            if (latencyMs > report.latencyMaxMs) {
                report.latencyMaxMs = latencyMs;
            }
        }
        m_frameState.CompleteFrame();
    }

    if (m_outputConfig.mode == AmfOutputMode::PostEncodePacketize) {
        SendAnnexBAsSlices(
            m_codec,
            reinterpret_cast<unsigned char*>(p),
            length,
            sendTimestampNs,
            isIdr,
            m_outputConfig.slicesPerFrame,
            EyeIndex()
        );
        return;
    }

    ParseFrameNals(
        m_codec,
        reinterpret_cast<uint8_t*>(p),
        length,
        sendTimestampNs,
        isIdr,
        frameComplete,
        EyeIndex()
    );
}

void VideoEncoderAMF::ApplyFrameProperties(const amf::AMFSurfacePtr& surface, bool insertIDR) {
    switch (m_codec) {
    case BALVR_CODEC_H264:
        // FIXME: This option doesn't work in drivers 22.3.1 - 22.5.1, but works in 22.10.3
        surface->SetProperty(AMF_VIDEO_ENCODER_INSERT_AUD, false);
        if (insertIDR) {
            Debug("Inserting IDR frame for H.264.\n");
            surface->SetProperty(AMF_VIDEO_ENCODER_INSERT_SPS, true);
            surface->SetProperty(AMF_VIDEO_ENCODER_INSERT_PPS, true);
            surface->SetProperty(
                AMF_VIDEO_ENCODER_FORCE_PICTURE_TYPE, AMF_VIDEO_ENCODER_PICTURE_TYPE_IDR
            );
        }
        break;
    case BALVR_CODEC_HEVC:
        // FIXME: This option works with 22.10.3, but may not work with older drivers
        surface->SetProperty(AMF_VIDEO_ENCODER_HEVC_INSERT_AUD, false);
        if (insertIDR) {
            Debug("Inserting IDR frame for H.265.\n");
            // Insert VPS,SPS,PPS
            // These options don't work properly on older AMD driver (Radeon Software 17.7, AMF
            // Runtime 1.4.4) Fixed in 18.9.2 & 1.4.9
            surface->SetProperty(AMF_VIDEO_ENCODER_HEVC_INSERT_HEADER, true);
            surface->SetProperty(
                AMF_VIDEO_ENCODER_HEVC_FORCE_PICTURE_TYPE, AMF_VIDEO_ENCODER_HEVC_PICTURE_TYPE_IDR
            );
        }
        break;
    case BALVR_CODEC_AV1:
        if (insertIDR) {
            Debug("Inserting IDR frame for AV1.\n");
            surface->SetProperty(AMF_VIDEO_ENCODER_AV1_FORCE_INSERT_SEQUENCE_HEADER, true);
            surface->SetProperty(
                AMF_VIDEO_ENCODER_AV1_FORCE_FRAME_TYPE, AMF_VIDEO_ENCODER_AV1_FORCE_FRAME_TYPE_KEY
            );
        }
        break;
    default:
        throw MakeException("Invalid video codec");
    }
}
