#pragma once

#include "BALVR-common/packet_types.h"
#include "TrackedDevice.h"
#include "openvr_driver_wrap.h"
#include <array>
#include <atomic>
#include <memory>
#include <mutex>
#include <optional>
#include <variant>
#ifdef _WIN32
#include "platform/win32/OvrDirectModeComponent.h"
#elif __linux__
#include "platform/linux/OvrDirectModeComponent.h"
#endif

class Controller;
class ViveTrackerProxy;

class CEncoder;
#ifdef _WIN32
class CD3DRender;
#elif __linux__
class Renderer;
#endif
class PoseHistory;

class Hmd : public TrackedDevice, vr::IVRDisplayComponent {
public:
    std::shared_ptr<PoseHistory> m_poseHistory;

    Hmd();
    virtual ~Hmd();
    void OnPoseUpdated(uint64_t targetTimestampNs, FfiDeviceMotion motion);
    bool StartStreaming();
    // The stream moved to the rate now in Settings_Instance() while connected: tell SteamVR and
    // rebuild what was created for the old rate.
    void ChangeRefreshRate();
    // g_settings already holds the new encoder settings. Rebuilds the video encoder, and the
    // composition target when the picture format changed. No work when the generations match.
    void RebuildEncoderForStreamSettings();
    void StopStreaming();
    void SetViewParams(const FfiViewParams params[2]);
    void SetProximityState(bool headsetIsWorn);
    void SetEyeGaze(const FfiEyeGaze& gaze);

    std::shared_ptr<CEncoder> Encoder() const;
#if defined(_WIN32) || defined(__linux__)
    std::shared_ptr<OvrDirectModeComponent> DirectModeComponent() const;
#endif

private:
    vr::ETrackedPropertyError AdvertiseOfferedRefreshRates();
    void AdvertiseRefreshRate();
    void RebuildEncoderForRefreshRate();

    // Hot-path handles: release-stored in activate(), acquire-loaded lock-free in
    // SetProximityState() / SetEyeGaze().
    std::atomic<vr::VRInputComponentHandle_t> m_proximity{ vr::k_ulInvalidInputComponentHandle };
    // Set when SteamVR games get the eye gaze (Prop_SupportsXrEyeGazeInteraction_Bool).
    std::atomic<vr::VRInputComponentHandle_t> m_eyeTracking{ vr::k_ulInvalidInputComponentHandle };

    mutable std::mutex m_viewParamsMutex;
    std::optional<std::array<FfiViewParams, 2>> m_viewParams;

    struct UnactivatedState {};
    struct BaseReadyState {
#ifdef _WIN32
        std::shared_ptr<CD3DRender> d3dRender;
#endif
#if defined(_WIN32) || defined(__linux__)
        std::shared_ptr<OvrDirectModeComponent> directModeComponent;
#endif
    };
    struct StreamReadyState {
#ifdef _WIN32
        std::shared_ptr<CD3DRender> d3dRender;
        int encoderRefreshRate = 0;
#endif
#if defined(_WIN32) || defined(__linux__)
        std::shared_ptr<OvrDirectModeComponent> directModeComponent;
#endif
        std::shared_ptr<CEncoder> encoder;
        unsigned long long builtStreamGeneration = 0;
        unsigned long long builtFramePipelineGeneration = 0;
    };
    using LifecycleState = std::variant<UnactivatedState, BaseReadyState, StreamReadyState>;

    mutable std::mutex m_lifecycleMutex;
    LifecycleState m_lifecycle{ UnactivatedState{} };

    std::wstring m_adapterName;

    std::shared_ptr<ViveTrackerProxy> m_viveTrackerProxy;

    // TrackedDevice
    virtual bool activate() final;
    virtual void* get_component(const char* component_name_and_version) final;

    // IVRDisplayComponent
    virtual void GetWindowBounds(int32_t* x, int32_t* y, uint32_t* width, uint32_t* height);
    virtual bool IsDisplayOnDesktop() { return false; }
    virtual bool IsDisplayRealDisplay();
    virtual void GetRecommendedRenderTargetSize(uint32_t* width, uint32_t* height);
    virtual void GetEyeOutputViewport(
        vr::EVREye eye, uint32_t* x, uint32_t* y, uint32_t* width, uint32_t* height
    );
    virtual void
    GetProjectionRaw(vr::EVREye eEye, float* pfLeft, float* pfRight, float* pfTop, float* pfBottom);
    virtual vr::DistortionCoordinates_t ComputeDistortion(vr::EVREye eEye, float fU, float fV);
    virtual bool ComputeInverseDistortion(
        vr::HmdVector2_t* pResult, vr::EVREye eEye, uint32_t unChannel, float fU, float fV
    );
};
