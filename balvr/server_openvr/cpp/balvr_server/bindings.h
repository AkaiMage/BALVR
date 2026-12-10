#pragma once

struct FfiFov {
    float left;
    float right;
    float up;
    float down;
};

struct FfiQuat {
    float x;
    float y;
    float z;
    float w;
};

struct FfiPose {
    FfiQuat orientation;
    float position[3];
};

struct FfiDeviceMotion {
    unsigned long long deviceID;
    FfiPose pose;
    float linearVelocity[3];
    float angularVelocity[3];
};

struct FfiViewParams {
    FfiPose pose;
    FfiFov fov;
};

struct FfiHandSkeleton {
    float jointPositions[31][3];
    FfiQuat jointRotations[31];
};

struct FfiHandData {
    const FfiDeviceMotion* controllerMotion;
    const FfiHandSkeleton* handSkeleton;
    bool isHandTracker;
    bool predictHandSkeleton;
};

enum FfiOpenvrPropertyType {
    Bool,
    Float,
    Int32,
    Uint64,
    Vector3,
    Double,
    String,
};

union FfiOpenvrPropertyValue {
    unsigned int bool_;
    float float_;
    int int32;
    unsigned long long uint64;
    float vector3[3];
    double double_;
    char string[256];
};

struct FfiOpenvrProperty {
    unsigned int key;
    FfiOpenvrPropertyType type;
    FfiOpenvrPropertyValue value;
};

enum FfiButtonType {
    BUTTON_TYPE_BINARY,
    BUTTON_TYPE_SCALAR,
};

struct FfiButtonValue {
    FfiButtonType type;
    union {
        unsigned int binary;
        float scalar;
    };
};

struct FfiDynamicEncoderParams {
    unsigned int updated;
    unsigned long long bitrate_bps;
    float framerate;
};

// Raw slider values. The renderer adds 1 to contrast and saturation, matching the shader.
// Red, green, and blue are channel gains; 1 leaves that channel unchanged.
// enabled == 0 means the switch is off; keep the constants already in use until SteamVR restarts.
struct FfiColorCorrection {
    unsigned int enabled;
    float brightness;
    float contrast;
    float saturation;
    float gamma;
    float sharpening;
    float red;
    float green;
    float blue;
};

struct FfiFoveatedEncodingParams {
    unsigned int encodedViewResolution[2];
    float viewRatio[2];
    float centerSize[2];
    float centerShifts[2][2];
    float edgeRatio[2];
};

struct FfiFoveationCenters {
    bool valid;
    float centerShifts[2][2];
};

struct FfiVrOcclusionQuad {
    float position[3];
    float orientation[4]; // x, y, z, w
    float size[2];        // width, height (meters, already inset for ATW safety)
};

struct FfiVrOcclusionEye {
    float position[3];
    float orientation[4]; // x, y, z, w
    float fov[4];         // left, right, up, down (radians)
};

struct FfiVrOcclusionMask {
    unsigned int count;
    FfiVrOcclusionQuad quads[4];
    FfiVrOcclusionEye eyes[2];
};

struct FfiVrPcOverlayQuad {
    float position[3];
    float orientation[4]; // x, y, z, w
    float size[2];        // width, height (meters)
    float uv[2][4];       // per-eye [left, right] u0, v0, u1, v1
    float opacity;
    float curve;          // half arc angle in radians (0 = flat)
    unsigned long long sharedHandle;
    unsigned int width;
    unsigned int height;
    unsigned int dxgiFormat;
};

struct FfiVrPcOverlayMask {
    unsigned int count;
    FfiVrPcOverlayQuad quads[8];
    FfiVrOcclusionEye eyes[2];
};

// Raw headset eye gaze for SteamVR's /eyetracking input component.
struct FfiEyeGaze {
    // The headset's eye tracker is running.
    bool active;
    // This sample has a gaze: false while it is missing or the eyes are closed.
    bool valid;
    // Head-local unit direction, -Z forward, +Y up, +X right.
    float direction[3];
    // Meters to where the gazes cross, 0 when unknown.
    float fixationDistance;
};

// Integer fields use -1 to keep BALVR's built-in behavior or the driver default.
// Toggle fields use -1 for default, 0 for off, and 1 for on.
struct FfiAmfSettings {
    unsigned int usage;
    unsigned int qualityPreset;
    unsigned int rateControlMethod;
    long long preencode;
    long long qvbrQualityLevel;
    long long vbvBufferHundredths;
    long long initialVbvFullness;
    long long peakBitratePercent;
    long long minQp;
    long long maxQp;
    long long minQpI;
    long long maxQpI;
    long long minQpP;
    long long maxQpP;
    long long qpI;
    long long qpP;
    long long qpB;
    long long maxAuSize;
    long long gopSize;
    long long hevcGopsPerIdr;
    long long intraPeriod;
    long long maxRefFrames;
    long long intraRefreshSize;
    long long slicesPerFrame;
    long long headerInsertionSpacing;
    long long headerInsertionMode;
    long long bPicPattern;
    long long bPicDeltaQp;
    long long refBPicDeltaQp;
    long long maxConsecutiveBFrames;
    long long bReference;
    long long maxLtrFrames;
    long long ltrMode;
    long long profileLevel;
    long long hevcTier;
    long long inputQueueSize;
    long long encoderInstance;
    long long maxTemporalLayers;
    long long numTemporalLayers;
    long long deblocking;
    long long enforceHrd;
    long long skipFrame;
    long long lowLatencyMode;
    long long halfPixel;
    long long quarterPixel;
    long long adaptiveMiniGop;
    long long smartAccessVideo;
    long long multiHwInstance;
    long long paLookaheadDepth;
    long long paSceneChangeDetection;
    long long paSceneChangeSensitivity;
    long long paStaticSceneDetection;
    long long paStaticSceneSensitivity;
    long long paFrameSad;
    long long paActivityType;
    long long paLtr;
    long long paPaqMode;
    long long paTaqMode;
    long long paHmqbMode;
    long long paCaqStrength;
    long long paInitialQpAfterSceneChange;
    long long paMaxQpBeforeForceSkip;
    long long av1LatencyMode;
    long long av1CdefMode;
    long long av1AqMode;
    long long av1ScreenContentTools;
    long long av1PaletteMode;
    long long av1ForceIntegerMv;
    long long av1ErrorResilientMode;
    long long av1CdfUpdate;
    long long av1CdfFrameEndUpdate;
    long long av1AlignmentMode;
    long long av1IntraRefreshMode;
    long long av1IntraRefreshStripes;
    long long av1MinQIndexIntra;
    long long av1MaxQIndexIntra;
    long long av1MinQIndexInter;
    long long av1MaxQIndexInter;
    long long av1QIndexIntra;
    long long av1QIndexInter;
    long long av1MinQIndexInterB;
    long long av1MaxQIndexInterB;
    long long av1QIndexInterB;
    bool enableAdaptiveFilter;
    bool centerBitratePriority;
};

struct Settings {
    int m_refreshRate;
    unsigned int m_renderWidth;
    unsigned int m_renderHeight;
    int m_recommendedTargetWidth;
    int m_recommendedTargetHeight;
    int m_nAdapterIndex;

    bool m_enableFoveatedEncoding;
    FfiFoveatedEncodingParams m_foveatedEncoding;

    bool m_enableColorCorrection;
    float m_brightness;
    float m_contrast;
    float m_saturation;
    float m_gamma;
    float m_sharpening;
    float m_gazeAaStrength;
    float m_red;
    float m_green;
    float m_blue;
    // Grain filter threshold in 8-bit levels of linear light. 0 turns the filter off.
    float m_grainFilterThreshold;

    int m_codec;
    int m_h264Profile;
    bool m_use10bitEncoder;
    double m_encodingGamma;
    bool m_enableHdr;
    // The client's decoder for m_codec. 0 when unknown.
    unsigned int m_decoderMaxLevel;          // level times ten, 61 for 6.1
    bool m_decoderHighTier;                  // HEVC: m_decoderMaxLevel holds in the high tier
    unsigned long long m_decoderMaxBitrate;  // bits per second
    bool m_forceHdrSrgbCorrection;
    bool m_clampHdrExtendedRange;
    bool m_enableAmfPreAnalysis;
    bool m_enableVbaq;
    bool m_enableAmfHmqb;
    bool m_useAmfPreproc;
    unsigned int m_amfPreProcSigma;
    unsigned int m_amfPreProcTor;
    FfiAmfSettings m_amf;
    unsigned int m_encoderQualityPreset;
    bool m_amdBitrateCorruptionFix;
    unsigned int m_nvencQualityPreset;
    unsigned int m_rateControlMode;
    bool m_fillerData;
    unsigned int m_entropyCoding;
    bool m_forceSwEncoding;
    unsigned int m_swThreadCount;
    unsigned int m_pyrowaveChroma;
    // Side of each eye's foveal 4:4:4 inset square in encoded pixels. 0 disables the inset.
    unsigned int m_fovealInsetSize;
    unsigned int m_fovealInsetBitrateMbps;

    unsigned int m_nvencTuningPreset;
    unsigned int m_nvencMultiPass;
    unsigned int m_nvencAdaptiveQuantizationMode;
    long long m_nvencLowDelayKeyFrameScale;
    long long m_nvencRefreshRate;
    bool m_nvencEnableIntraRefresh;
    long long m_nvencIntraRefreshPeriod;
    long long m_nvencIntraRefreshCount;
    long long m_nvencMaxNumRefFrames;
    long long m_nvencGopLength;
    long long m_nvencPFrameStrategy;
    long long m_nvencRateControlMode;
    long long m_nvencRcBufferSize;
    long long m_nvencRcInitialDelay;
    long long m_nvencRcMaxBitrate;
    long long m_nvencRcAverageBitrate;
    bool m_nvencEnableWeightedPrediction;

    unsigned long long m_minimumIdrIntervalMs;

    bool m_enableViveTrackerProxy = false;
    bool m_trackingRefOnly = false;

    bool m_enableControllers;
    bool m_controllerIsTracker = false;
    bool m_enableBodyTrackingFakeVive = false;
    bool m_useSeparateHandTrackers = false;

    // Encoder settings currently applied. The running encoder rebuilds when either changes.
    // The frame-pipeline value also covers the composition target (resolution, HDR, 10-bit,
    // color correction, foveation).
    unsigned long long m_streamGeneration = 0;
    unsigned long long m_framePipelineGeneration = 0;
};

extern "C" const unsigned char* FRAME_RENDER_VS_CSO_PTR;
extern "C" unsigned int FRAME_RENDER_VS_CSO_LEN;
extern "C" const unsigned char* FRAME_RENDER_PS_CSO_PTR;
extern "C" unsigned int FRAME_RENDER_PS_CSO_LEN;
extern "C" const unsigned char* QUAD_SHADER_CSO_PTR;
extern "C" unsigned int QUAD_SHADER_CSO_LEN;
extern "C" const unsigned char* COMPRESS_AXIS_ALIGNED_CSO_PTR;
extern "C" unsigned int COMPRESS_AXIS_ALIGNED_CSO_LEN;
extern "C" const unsigned char* COLOR_CORRECTION_CSO_PTR;
extern "C" unsigned int COLOR_CORRECTION_CSO_LEN;
extern "C" const unsigned char* GRAIN_FILTER_CSO_PTR;
extern "C" unsigned int GRAIN_FILTER_CSO_LEN;
extern "C" const unsigned char* GRAIN_LUMA_CSO_PTR;
extern "C" unsigned int GRAIN_LUMA_CSO_LEN;
extern "C" const unsigned char* GRAIN_MASK_CSO_PTR;
extern "C" unsigned int GRAIN_MASK_CSO_LEN;
extern "C" const unsigned char* RGBTOYUV420_CSO_PTR;
extern "C" unsigned int RGBTOYUV420_CSO_LEN;
extern "C" const unsigned char* RGB_TO_NV12_CSO_PTR;
extern "C" unsigned int RGB_TO_NV12_CSO_LEN;

extern "C" const unsigned char* QUAD_SHADER_COMP_SPV_PTR;
extern "C" unsigned int QUAD_SHADER_COMP_SPV_LEN;
extern "C" const unsigned char* OVERLAY_PANEL_SHADER_COMP_SPV_PTR;
extern "C" unsigned int OVERLAY_PANEL_SHADER_COMP_SPV_LEN;
extern "C" const unsigned char* EYE_BLIT_SHADER_COMP_SPV_PTR;
extern "C" unsigned int EYE_BLIT_SHADER_COMP_SPV_LEN;
extern "C" const unsigned char* COLOR_SHADER_COMP_SPV_PTR;
extern "C" unsigned int COLOR_SHADER_COMP_SPV_LEN;
extern "C" const unsigned char* FFR_SHADER_COMP_SPV_PTR;
extern "C" unsigned int FFR_SHADER_COMP_SPV_LEN;
extern "C" const unsigned char* RGBTOYUV420_SHADER_COMP_SPV_PTR;
extern "C" unsigned int RGBTOYUV420_SHADER_COMP_SPV_LEN;

extern "C" const char* g_sessionPath;
extern "C" const char* g_driverRootDir;

extern "C" void LogError(const char* stringPtr);
extern "C" void LogWarn(const char* stringPtr);
extern "C" void LogInfo(const char* stringPtr);
extern "C" void LogDebug(const char* stringPtr);
extern "C" void LogEncoder(const char* stringPtr);
extern "C" void LogPeriodically(const char* tag, const char* stringPtr);
extern "C" void DriverReadyIdle(bool setDefaultChaprone);
extern "C" void SetVideoConfigNals(const unsigned char* configBuffer, int len, int codec);
extern "C" void VideoSend(
    unsigned long long targetTimestampNs,
    unsigned char* buf,
    int len,
    bool isIdr,
    bool isFrameComplete,
    unsigned char eyeIndex
);
// One foveal 4:4:4 inset picture. left/right are each eye's top-left of its square in that eye's
// encoded picture.
extern "C" void InsetVideoSend(
    unsigned long long targetTimestampNs,
    unsigned char* buf,
    int len,
    unsigned short leftX,
    unsigned short leftY,
    unsigned short rightX,
    unsigned short rightY
);
extern "C" void
HapticsSend(unsigned long long path, float duration_s, float frequency, float amplitude);
extern "C" void SetGameWindowPid(unsigned int pid);
extern "C" void ClearGameWindowPid(unsigned int pid);
extern "C" void ShutdownRuntime();
extern "C" unsigned long long PathStringToHash(const char* path);
extern "C" void ReportPresent(unsigned long long timestamp_ns, unsigned long long offset_ns);
extern "C" void ReportComposed(unsigned long long timestamp_ns, unsigned long long offset_ns);
extern "C" void GetTransportToeConfig(float* outStrength, bool* outAdaptive);
extern "C" void ReportEncoderTransportToe(unsigned long long timestamp_ns, float toeK);
extern "C" FfiDynamicEncoderParams GetDynamicEncoderParams();
// The foveal inset's bitrate when Adaptive bitrate sets it, 0 to keep m_fovealInsetBitrateMbps.
extern "C" unsigned long long GetFovealInsetBitrateBps();
extern "C" FfiColorCorrection GetColorCorrection();
extern "C" FfiFoveationCenters GetEyeTrackedFoveationCenters(unsigned long long targetTimestampNs);
extern "C" FfiVrOcclusionMask GetVrOcclusionMask(unsigned long long targetTimestampNs);
extern "C" FfiVrPcOverlayMask GetVrPcOverlayQuads(unsigned long long targetTimestampNs);
extern "C" bool CloneHeadPoseForRecomposite(
    unsigned long long srcTimestampNs, unsigned long long dstTimestampNs
);
extern "C" void ReportEncoderFoveationCenters(
    unsigned long long targetTimestampNs, float leftX, float leftY, float rightX, float rightY
);
// Returns the buffer size the serial number needs, NUL included. Writes at most outCapacity bytes.
extern "C" unsigned long long
GetSerialNumber(unsigned long long deviceID, char* outString, unsigned long long outCapacity);
extern "C" void SetOpenvrProps(void* instancePtr, unsigned long long deviceID);
extern "C" void RegisterButtons(void* instancePtr, unsigned long long deviceID);
extern "C" void WaitForVSync();

// The vsync grid, in Rust. The driver starts and stops the announcer with its own lifetime, holds
// Present against the grid, and reads the skipped tick count, without keeping a copy of any of it.
extern "C" void StartVsyncAnnouncer();
extern "C" void StopVsyncAnnouncer();
extern "C" void PaceAfterPresent(unsigned int throttleFrames);
extern "C" unsigned int TakeSkippedVsyncs();

extern "C" void CppInit(bool earlyHmdInitialization, Settings settings);
extern "C" void* CppOpenvrEntryPoint(const char* pInterfaceName, int* pReturnCode);
extern "C" void InitializeRuntime();
extern "C" bool InitializeStreaming(Settings settings);
extern "C" void DeinitializeStreaming();
// Copy settings into the running driver and rebuild the video encoder. SteamVR stays up.
// The headset stays connected; the caller inserts an IDR by recreating the encoder.
extern "C" void ApplyStreamSettings(Settings settings);
// The connected stream moved to a new refresh rate: retime the display and rebuild the video
// encoder, which copied the old rate when it was created.
extern "C" void ChangeStreamRefreshRate(float refreshRate);
// Called by the vsync grid in Rust, which owns the schedule. Declaring the vsync is the only part
// of it that has to stay on this side, because the interface is C++. The offset is in seconds and
// runs negative when the announcement lands after the point it describes.
extern "C" void SendVSync(double offsetSeconds);
extern "C" void RequestIDR();
extern "C" void SetTracking(
    unsigned long long targetTimestampNs,
    float controllerPoseTimeOffsetS,
    // Null when the headset pose is unknown.
    const FfiDeviceMotion* headMotion,
    FfiHandData leftHandData,
    FfiHandData rightHandData,
    const FfiDeviceMotion* bodyTrackerMotions,
    int bodyTrackerMotionCount
);
extern "C" void RequestDriverResync();
extern "C" void ShutdownSteamvr();
// The refresh rate the user picked in SteamVR's settings, in Rust, which stores it as BALVR's
// preferred FPS.
extern "C" void SetPreferredRefreshRate(float refreshRate);
// The refresh rates SteamVR's picker should list: what the last connected client supports, or a
// default list before any client has connected. Returns how many were written to `out`.
extern "C" unsigned int GetOfferedRefreshRates(float* out, unsigned int capacity);

extern "C" void SetOpenvrProperty(void* instancePtr, FfiOpenvrProperty prop);
extern "C" void SetOpenvrPropByDeviceID(unsigned long long deviceID, FfiOpenvrProperty prop);
extern "C" void RegisterButton(void* instancePtr, unsigned long long buttonID);
extern "C" void SetLocalViewParams(const FfiViewParams params[2]);
extern "C" void SetBattery(unsigned long long deviceID, float gauge_value, bool is_plugged);
extern "C" void SetButton(unsigned long long buttonID, FfiButtonValue value);
extern "C" void SetProximityState(bool headset_is_worn);
extern "C" void SetEyeGaze(FfiEyeGaze gaze);

extern "C" void InitOpenvrClient();
extern "C" void ShutdownOpenvrClient();
extern "C" void SetChaperoneArea(float areaWidth, float areaHeight);

// NalParsing.cpp
void ParseFrameNals(
    int codec,
    unsigned char* buf,
    int len,
    unsigned long long targetTimestampNs,
    bool isIdr,
    bool isFrameComplete,
    int eyeIndex
);

// CrashHandler.cpp
void HookCrashHandler();

// balvr_server.cpp
const Settings* Settings_Instance();
// Writes the rate being streamed into SteamVR's refresh rate picker.
void PublishRefreshRate(float refreshRate);
