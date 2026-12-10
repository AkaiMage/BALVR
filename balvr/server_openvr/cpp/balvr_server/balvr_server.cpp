#ifdef _WIN32
#include "platform/win32/CEncoder.h"
#include <windows.h>
#elif __APPLE__
#include "platform/macos/CEncoder.h"
#endif
#include "Controller.h"
#include "FakeViveTracker.h"
#include "HMD.h"
#include "Logger.h"
#include "Paths.h"
#include "PoseHistory.h"
#include "TrackedDevice.h"
#include "bindings.h"
#include "driverlog.h"
#include "openvr_driver_wrap.h"
#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstring>
#include <map>
#include <optional>

#ifdef __linux__
#include "include/openvr_math.h"
std::unique_ptr<vr::HmdMatrix34_t> GetInvZeroPose();

std::unique_ptr<vr::HmdMatrix34_t> GetRawZeroPose() {
    auto invZeroPose = GetInvZeroPose();
    if (invZeroPose == nullptr) {
        return nullptr;
    }
    return std::make_unique<vr::HmdMatrix34_t>(vrmath::matInv33(*invZeroPose));
}

bool IsOpenvrClientReady();
#endif
void _SetChaperoneArea(float areaWidth, float areaHeight);

vr::EVREventType VendorEvent_BALVRDriverResync
    = (vr::EVREventType)(vr::VREvent_VendorSpecific_Reserved_Start + ((vr::EVREventType)0xC0));

static void load_debug_privilege(void) {
#ifdef _WIN32
    const DWORD flags = TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY;
    TOKEN_PRIVILEGES tp;
    HANDLE token;
    LUID val;

    if (!OpenProcessToken(GetCurrentProcess(), flags, &token)) {
        return;
    }

    if (!!LookupPrivilegeValue(NULL, SE_DEBUG_NAME, &val)) {
        tp.PrivilegeCount = 1;
        tp.Privileges[0].Luid = val;
        tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;

        AdjustTokenPrivileges(token, false, &tp, sizeof(tp), NULL, NULL);
    }

    if (!!LookupPrivilegeValue(NULL, SE_INC_BASE_PRIORITY_NAME, &val)) {
        tp.PrivilegeCount = 1;
        tp.Privileges[0].Luid = val;
        tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;

        if (!AdjustTokenPrivileges(token, false, &tp, sizeof(tp), NULL, NULL)) {
            Warn("[GPU PRIO FIX] Could not set privilege to increase GPU priority\n");
        }
    }

    Debug("[GPU PRIO FIX] Succeeded to set some sort of priority.\n");

    CloseHandle(token);
#endif
}

// SteamVR's refresh rate picker is the /settings/steamvr/preferredRefreshRate setting. The
// compositor follows it at runtime now that the HMD advertises runtime framerate changes, so it
// has to agree with the rate BALVR streams at, in both directions:
//  - BALVR to SteamVR: PublishRefreshRate() writes the negotiated rate into the setting.
//  - SteamVR to BALVR: a pick that differs from the streaming rate becomes BALVR's preferred FPS,
//    which the next connection negotiates. The running stream keeps its rate until then.
static const char* const kRefreshSettingSection = vr::k_pch_SteamVR_Section;
static const char* const kRefreshSettingKey = vr::k_pch_SteamVR_PreferredRefreshRate;

// The last value of the setting this driver has either written or seen, so a write of its own is
// not mistaken for a pick in the picker. Starts Uninitialized until the first look after launch.
struct RefreshRateSyncState {
    enum class Phase { Uninitialized, Synced };
    Phase phase = Phase::Uninitialized;
    float lastSeenHz = 0.0f;
};
static std::mutex g_refreshSyncMutex;
static RefreshRateSyncState g_refreshSyncState;

void PublishRefreshRate(float refreshRate) {
    if (refreshRate <= 0.0f) {
        return;
    }

    std::lock_guard<std::mutex> lock(g_refreshSyncMutex);
    vr::EVRSettingsError error = vr::VRSettingsError_None;
    const float current
        = vr::VRSettings()->GetFloat(kRefreshSettingSection, kRefreshSettingKey, &error);
    g_refreshSyncState = { RefreshRateSyncState::Phase::Synced, refreshRate };
    if (error == vr::VRSettingsError_None && current == refreshRate) {
        return;
    }

    Warn("[refresh-rate sync] SteamVR picker %.1f Hz -> %.1f Hz (the rate being streamed)\n",
         error == vr::VRSettingsError_None ? current : -1.0f,
         refreshRate);
    vr::VRSettings()->SetFloat(kRefreshSettingSection, kRefreshSettingKey, refreshRate, &error);
    if (error != vr::VRSettingsError_None) {
        Warn("[refresh-rate sync] could not write the SteamVR refresh rate setting (error %d)\n",
             static_cast<int>(error));
    }
}

static void RefreshRateSync(bool force) {
    using clock = std::chrono::steady_clock;
    static auto nextPoll = clock::now();

    const auto now = clock::now();
    if (!force && now < nextPoll) {
        return;
    }
    nextPoll = now + std::chrono::milliseconds(500);

    bool needsPublish = false;
    float streaming = 0.0f;
    float pickedToSet = 0.0f;

    {
        std::lock_guard<std::mutex> lock(g_refreshSyncMutex);
        vr::EVRSettingsError error = vr::VRSettingsError_None;
        const float picked
            = vr::VRSettings()->GetFloat(kRefreshSettingSection, kRefreshSettingKey, &error);
        if (error != vr::VRSettingsError_None) {
            return;
        }
        if (g_refreshSyncState.phase == RefreshRateSyncState::Phase::Synced
            && picked == g_refreshSyncState.lastSeenHz) {
            return;
        }

        streaming = static_cast<float>(Settings_Instance()->m_refreshRate);
        if (g_refreshSyncState.phase == RefreshRateSyncState::Phase::Uninitialized) {
            // First look since SteamVR launched. The setting keeps whatever was picked last time,
            // which says nothing about what BALVR will stream, so BALVR's rate wins.
            g_refreshSyncState = { RefreshRateSyncState::Phase::Synced, picked };
            needsPublish = true;
        } else {
            g_refreshSyncState = { RefreshRateSyncState::Phase::Synced, picked };
            if (picked != streaming) {
                pickedToSet = picked;
            }
        }
    }

    if (needsPublish) {
        PublishRefreshRate(streaming);
        return;
    }

    if (pickedToSet > 0.0f) {
        Warn("[refresh-rate sync] SteamVR picker set %.1f Hz while streaming %.1f Hz, using it as the "
             "preferred FPS for the next connection\n",
             pickedToSet,
             streaming);
        SetPreferredRefreshRate(pickedToSet);
    }
}

enum class DriverLifecycle : uint8_t {
    Uninitialized,
    EarlyHmdOnly,
    DevicesActive,
    ShuttingDown,
    CleanedUp,
};

class DriverProvider : public vr::IServerTrackedDeviceProvider {
public:
    bool early_hmd_initialization = false;
    DriverLifecycle lifecycle = DriverLifecycle::Uninitialized;

    std::unique_ptr<Hmd> hmd;
    std::unique_ptr<Controller> left_controller, right_controller;
    std::unique_ptr<Controller> left_hand_tracker, right_hand_tracker;
    std::array<std::unique_ptr<FakeViveTracker>, 8> body_trackers;

    std::map<uint64_t, TrackedDevice*> tracked_devices;

    virtual vr::EVRInitError Init(vr::IVRDriverContext* pContext) override {
        InitializeRuntime(); // sets up rust logging/runtime, keep first
        Debug("DriverProvider::Init");

        VR_INIT_SERVER_DRIVER_CONTEXT(pContext);
        InitDriverLog(vr::VRDriverLog());

        if (this->early_hmd_initialization) {
            auto new_hmd = std::make_unique<Hmd>();
            // Note: we disable awaiting for Activate() call. That will only be called after
            // IServerTrackedDeviceProvider::Init() (this function) returns.
            if (new_hmd->register_device(false) != RegistrationResult::FailedToAdd) {
                this->hmd = std::move(new_hmd);
                this->tracked_devices.insert({ HEAD_ID, this->hmd.get() });
                this->lifecycle = DriverLifecycle::EarlyHmdOnly;
            }
        }

        return vr::VRInitError_None;
    }
    virtual void Cleanup() override {
        Debug("DriverProvider::Cleanup");

        this->tracked_devices.clear();
        for (auto& tracker : this->body_trackers) {
            tracker.reset();
        }
        this->left_hand_tracker.reset();
        this->right_hand_tracker.reset();
        this->left_controller.reset();
        this->right_controller.reset();
        this->hmd.reset();
        this->lifecycle = DriverLifecycle::CleanedUp;

        CleanupDriverLog();

        VR_CLEANUP_SERVER_DRIVER_CONTEXT();
    }
    virtual const char* const* GetInterfaceVersions() override { return vr::k_InterfaceVersions; }
    virtual const char* GetTrackedDeviceDriverVersion() {
        return vr::ITrackedDeviceServerDriver_Version;
    }
    virtual void RunFrame() override {
        RefreshRateSync(false);

        vr::VREvent_t event;
        while (vr::VRServerDriverHost()->PollNextEvent(&event, sizeof(vr::VREvent_t))) {
            if (event.eventType == vr::VREvent_SteamVRSectionSettingChanged) {
                RefreshRateSync(true);
            }

            if (event.eventType == vr::VREvent_Input_HapticVibration) {
                Debug("DriverProvider: Received HapticVibration event");

                vr::VREvent_HapticVibration_t haptics = event.data.hapticVibration;

                uint64_t id = 0;
                if (this->left_controller
                    && haptics.containerHandle == this->left_controller->prop_container) {
                    id = HAND_LEFT_ID;
                } else if (this->right_controller
                           && haptics.containerHandle == this->right_controller->prop_container) {
                    id = HAND_RIGHT_ID;
                }

                HapticsSend(id, haptics.fDurationSeconds, haptics.fFrequency, haptics.fAmplitude);
            } else if (event.eventType == vr::VREvent_SceneApplicationChanged) {
                SetGameWindowPid(event.data.process.pid);
            } else if (event.eventType == vr::VREvent_ProcessQuit) {
                ClearGameWindowPid(event.data.process.pid);
            }

// remove?
#ifdef __linux__
            if (event.eventType == vr::VREvent_ChaperoneUniverseHasChanged
                     || event.eventType == vr::VREvent_ChaperoneRoomSetupCommitted
                     || event.eventType == vr::VREvent_ChaperoneFlushCache
                     || event.eventType == vr::VREvent_ChaperoneSettingsHaveChanged
                     || event.eventType == vr::VREvent_SeatedZeroPoseReset
                     || event.eventType == vr::VREvent_StandingZeroPoseReset
                     || event.eventType == vr::VREvent_SceneApplicationChanged
                     || event.eventType == VendorEvent_BALVRDriverResync) {
                if (hmd && hmd->m_poseHistory) {
                    auto rawZeroPose = GetRawZeroPose();
                    if (rawZeroPose != nullptr) {
                        hmd->m_poseHistory->SetTransform(*rawZeroPose);
                    }
                }
            }
#endif
        }
        if (vr::VRServerDriverHost()->IsExiting()
            && this->lifecycle != DriverLifecycle::ShuttingDown
            && this->lifecycle != DriverLifecycle::CleanedUp) {
            Debug("DriverProvider: Received shutdown event");

            this->lifecycle = DriverLifecycle::ShuttingDown;
            ShutdownRuntime();
        }
    }
    virtual bool ShouldBlockStandbyMode() override { return false; }
    virtual void EnterStandby() override { Debug("DriverProvider::EnterStandby"); }
    virtual void LeaveStandby() override { Debug("DriverProvider::LeaveStandby"); }
} g_driver_provider;

// bindings for Rust

const unsigned char* FRAME_RENDER_VS_CSO_PTR;
unsigned int FRAME_RENDER_VS_CSO_LEN;
const unsigned char* FRAME_RENDER_PS_CSO_PTR;
unsigned int FRAME_RENDER_PS_CSO_LEN;
const unsigned char* QUAD_SHADER_CSO_PTR;
unsigned int QUAD_SHADER_CSO_LEN;
const unsigned char* COMPRESS_AXIS_ALIGNED_CSO_PTR;
unsigned int COMPRESS_AXIS_ALIGNED_CSO_LEN;
const unsigned char* COLOR_CORRECTION_CSO_PTR;
unsigned int COLOR_CORRECTION_CSO_LEN;
const unsigned char* GRAIN_FILTER_CSO_PTR;
unsigned int GRAIN_FILTER_CSO_LEN;
const unsigned char* GRAIN_LUMA_CSO_PTR;
unsigned int GRAIN_LUMA_CSO_LEN;
const unsigned char* GRAIN_MASK_CSO_PTR;
unsigned int GRAIN_MASK_CSO_LEN;
const unsigned char* RGBTOYUV420_CSO_PTR;
unsigned int RGBTOYUV420_CSO_LEN;
const unsigned char* RGB_TO_NV12_CSO_PTR;
unsigned int RGB_TO_NV12_CSO_LEN;

const unsigned char* QUAD_SHADER_COMP_SPV_PTR;
unsigned int QUAD_SHADER_COMP_SPV_LEN;
const unsigned char* OVERLAY_PANEL_SHADER_COMP_SPV_PTR;
unsigned int OVERLAY_PANEL_SHADER_COMP_SPV_LEN;
const unsigned char* EYE_BLIT_SHADER_COMP_SPV_PTR;
unsigned int EYE_BLIT_SHADER_COMP_SPV_LEN;
const unsigned char* COLOR_SHADER_COMP_SPV_PTR;
unsigned int COLOR_SHADER_COMP_SPV_LEN;
const unsigned char* FFR_SHADER_COMP_SPV_PTR;
unsigned int FFR_SHADER_COMP_SPV_LEN;
const unsigned char* RGBTOYUV420_SHADER_COMP_SPV_PTR;
unsigned int RGBTOYUV420_SHADER_COMP_SPV_LEN;

const char* g_sessionPath;
const char* g_driverRootDir;

Settings g_settings;
const Settings* Settings_Instance() { return &g_settings; }

void CppInit(bool earlyHmdInitialization, Settings settings) {
    g_driver_provider.early_hmd_initialization = earlyHmdInitialization;

    HookCrashHandler();

    // Initialize path constants
    init_paths();

    g_settings = settings;

    load_debug_privilege();
}

void* CppOpenvrEntryPoint(const char* interface_name, int* return_code) {
    if (std::string(interface_name) == vr::IServerTrackedDeviceProvider_Version) {
        *return_code = vr::VRInitError_None;
        return &g_driver_provider;
    } else {
        *return_code = vr::VRInitError_Init_InterfaceNotFound;
        return nullptr;
    }
}

bool InitializeStreaming(Settings settings) {
    g_settings = settings;

#ifdef __linux__
    if (g_driver_provider.hmd) {
        if (auto directMode = g_driver_provider.hmd->DirectModeComponent()) {
            directMode->RequestEncoderReset();
        }
    }
#endif

    if (g_driver_provider.lifecycle != DriverLifecycle::DevicesActive) {
        if (!g_driver_provider.hmd) {
            auto new_hmd = std::make_unique<Hmd>();
            if (new_hmd->register_device(false) == RegistrationResult::FailedToAdd) {
                Error("Failed to register HMD");
                return false;
            }
            g_driver_provider.hmd = std::move(new_hmd);
            g_driver_provider.tracked_devices.insert({ HEAD_ID, g_driver_provider.hmd.get() });
        }

        // Note: for controllers, hands and trackers don't bail out if registration fails
        if (Settings_Instance()->m_enableControllers) {
            auto controllerSkeletonLevel = Settings_Instance()->m_useSeparateHandTrackers
                ? vr::VRSkeletalTracking_Estimated
                : vr::VRSkeletalTracking_Partial;

            auto left_controller = std::make_unique<Controller>(HAND_LEFT_ID, controllerSkeletonLevel);
            if (left_controller->register_device(true) != RegistrationResult::FailedToAdd) {
                g_driver_provider.tracked_devices.insert(
                    { HAND_LEFT_ID, left_controller.get() }
                );
                g_driver_provider.left_controller = std::move(left_controller);
            }

            auto right_controller = std::make_unique<Controller>(HAND_RIGHT_ID, controllerSkeletonLevel);
            if (right_controller->register_device(true) != RegistrationResult::FailedToAdd) {
                g_driver_provider.tracked_devices.insert(
                    { HAND_RIGHT_ID, right_controller.get() }
                );
                g_driver_provider.right_controller = std::move(right_controller);
            }

            if (Settings_Instance()->m_useSeparateHandTrackers) {
                auto left_hand_tracker
                    = std::make_unique<Controller>(HAND_TRACKER_LEFT_ID, vr::VRSkeletalTracking_Full);
                if (left_hand_tracker->register_device(true) != RegistrationResult::FailedToAdd) {
                    g_driver_provider.tracked_devices.insert(
                        { HAND_TRACKER_LEFT_ID, left_hand_tracker.get() }
                    );
                    g_driver_provider.left_hand_tracker = std::move(left_hand_tracker);
                }

                auto right_hand_tracker
                    = std::make_unique<Controller>(HAND_TRACKER_RIGHT_ID, vr::VRSkeletalTracking_Full);
                if (right_hand_tracker->register_device(true) != RegistrationResult::FailedToAdd) {
                    g_driver_provider.tracked_devices.insert(
                        { HAND_TRACKER_RIGHT_ID, right_hand_tracker.get() }
                    );
                    g_driver_provider.right_hand_tracker = std::move(right_hand_tracker);
                }
            }
        }

        g_driver_provider.lifecycle = DriverLifecycle::DevicesActive;
    }

    return g_driver_provider.hmd && g_driver_provider.hmd->StartStreaming();
}

void ApplyStreamSettings(Settings settings) {
    g_settings = settings;

    if (g_driver_provider.hmd) {
        g_driver_provider.hmd->RebuildEncoderForStreamSettings();
    }
}

void DeinitializeStreaming() {
#ifdef __linux__
    if (g_driver_provider.hmd) {
        if (auto directMode = g_driver_provider.hmd->DirectModeComponent()) {
            directMode->RequestEncoderShutdown();
        }
    }
#endif

    if (g_driver_provider.hmd) {
        g_driver_provider.hmd->StopStreaming();
    }
}

void ChangeStreamRefreshRate(float refreshRate) {
    if (!(refreshRate > 0.0f)) {
        return;
    }

    // Encoders and the compositor read the rate from the settings, so it changes there first.
    g_settings.m_refreshRate = static_cast<int>(refreshRate);

    if (g_driver_provider.hmd) {
        g_driver_provider.hmd->ChangeRefreshRate();
    }
}

void SendVSync(double offsetSeconds) { vr::VRServerDriverHost()->VsyncEvent(offsetSeconds); }

void RequestIDR() {
#ifdef _WIN32
    if (g_driver_provider.hmd) {
        if (auto encoder = g_driver_provider.hmd->Encoder()) {
            encoder->InsertIDR();
        }
    }
#elif __linux__
    if (g_driver_provider.hmd) {
        if (auto directMode = g_driver_provider.hmd->DirectModeComponent()) {
            directMode->RequestIdr();
        }
    }
#endif
}

void SetTracking(
    unsigned long long targetTimestampNs,
    float controllerPoseTimeOffsetS,
    const FfiDeviceMotion* headMotion,
    FfiHandData leftHandData,
    FfiHandData rightHandData,
    const FfiDeviceMotion* bodyTrackerMotions,
    int bodyTrackerMotionCount
) {
    // Null while the headset pose is unknown: SteamVR keeps the last pose rather than a zero one.
    if (g_driver_provider.hmd && headMotion) {
        g_driver_provider.hmd->OnPoseUpdated(targetTimestampNs, *headMotion);
    }

    if (g_driver_provider.left_hand_tracker) {
        g_driver_provider.left_hand_tracker->OnPoseUpdate(
            targetTimestampNs, controllerPoseTimeOffsetS, leftHandData
        );
    }

    if (g_driver_provider.left_controller) {
        g_driver_provider.left_controller->OnPoseUpdate(
            targetTimestampNs, controllerPoseTimeOffsetS, leftHandData
        );
    }

    if (g_driver_provider.right_hand_tracker) {
        g_driver_provider.right_hand_tracker->OnPoseUpdate(
            targetTimestampNs, controllerPoseTimeOffsetS, rightHandData
        );
    }

    if (g_driver_provider.right_controller) {
        g_driver_provider.right_controller->OnPoseUpdate(
            targetTimestampNs, controllerPoseTimeOffsetS, rightHandData
        );
    }

    if (Settings_Instance()->m_enableBodyTrackingFakeVive) {
        const uint64_t bodySlotIds[8] = {
            BODY_CHEST_ID,       BODY_HIPS_ID,       BODY_LEFT_ELBOW_ID, BODY_RIGHT_ELBOW_ID,
            BODY_LEFT_KNEE_ID,   BODY_LEFT_FOOT_ID,  BODY_RIGHT_KNEE_ID, BODY_RIGHT_FOOT_ID,
        };
        const FfiDeviceMotion* bodyMotions[8] = {};

        for (int i = 0; i < bodyTrackerMotionCount; i++) {
            const uint64_t id = bodyTrackerMotions[i].deviceID;
            for (int slot = 0; slot < 8; ++slot) {
                if (bodySlotIds[slot] == id) {
                    bodyMotions[slot] = &bodyTrackerMotions[i];
                    // A body tracker joins SteamVR the first time its body part is tracked, so
                    // motion trackers connected in the headset appear without restarting SteamVR.
                    // Activation is not awaited to keep this tracking thread from stalling.
                    if (!g_driver_provider.body_trackers[slot]) {
                        auto tracker = std::make_unique<FakeViveTracker>(id);
                        // Kept even when registration fails, so it is not retried on every pose.
                        tracker->register_device(false);
                        g_driver_provider.tracked_devices.insert({ id, tracker.get() });
                        g_driver_provider.body_trackers[slot] = std::move(tracker);
                    }
                    break;
                }
            }
        }

        for (int slot = 0; slot < 8; ++slot) {
            if (auto* tracker = g_driver_provider.body_trackers[slot].get()) {
                tracker->OnPoseUpdated(targetTimestampNs, bodyMotions[slot]);
            }
        }
    }
}

void RequestDriverResync() {
    if (g_driver_provider.hmd) {
        vr::VRServerDriverHost()->VendorSpecificEvent(
            g_driver_provider.hmd->object_id, VendorEvent_BALVRDriverResync, {}, 0
        );
    }
}

void ShutdownSteamvr() {
    if (g_driver_provider.hmd) {
        vr::VRServerDriverHost()->VendorSpecificEvent(
            g_driver_provider.hmd->object_id, vr::VREvent_DriverRequestedQuit, {}, 0
        );
    }
}

void SetOpenvrProperty(void* instancePtr, FfiOpenvrProperty prop) {
    ((TrackedDevice*)instancePtr)->set_prop(prop);
}

void SetOpenvrPropByDeviceID(unsigned long long deviceID, FfiOpenvrProperty prop) {
    auto device_it = g_driver_provider.tracked_devices.find(deviceID);

    if (device_it != g_driver_provider.tracked_devices.end()) {
        device_it->second->set_prop(prop);
    }
}

void RegisterButton(void* instancePtr, unsigned long long buttonID) {
    // Todo: move RegisterButton to generic TrackedDevice interface
    ((Controller*)instancePtr)->RegisterButton(buttonID);
}

void SetLocalViewParams(const FfiViewParams params[2]) {
    if (g_driver_provider.hmd) {
        g_driver_provider.hmd->SetViewParams(params);
    }
}

void SetBattery(unsigned long long deviceID, float gauge_value, bool is_plugged) {
    auto device_it = g_driver_provider.tracked_devices.find(deviceID);

    if (device_it != g_driver_provider.tracked_devices.end()) {
        vr::VRProperties()->SetFloatProperty(
            device_it->second->prop_container, vr::Prop_DeviceBatteryPercentage_Float, gauge_value
        );
        vr::VRProperties()->SetBoolProperty(
            device_it->second->prop_container, vr::Prop_DeviceIsCharging_Bool, is_plugged
        );
    }
}

void SetButton(unsigned long long buttonID, FfiButtonValue value) {
    if (LEFT_CONTROLLER_BUTTON_MAPPING.find(buttonID) != LEFT_CONTROLLER_BUTTON_MAPPING.end()) {
        if (g_driver_provider.left_controller) {
            g_driver_provider.left_controller->SetButton(buttonID, value);
        }
        if (g_driver_provider.left_hand_tracker) {
            g_driver_provider.left_hand_tracker->SetButton(buttonID, value);
        }
    } else if (RIGHT_CONTROLLER_BUTTON_MAPPING.find(buttonID)
               != RIGHT_CONTROLLER_BUTTON_MAPPING.end()) {
        if (g_driver_provider.right_controller) {
            g_driver_provider.right_controller->SetButton(buttonID, value);
        }
        if (g_driver_provider.right_hand_tracker) {
            g_driver_provider.right_hand_tracker->SetButton(buttonID, value);
        }
    }
}

void SetProximityState(bool headset_is_worn) {
    if (g_driver_provider.hmd) {
        g_driver_provider.hmd->SetProximityState(headset_is_worn);
    }
}

void SetEyeGaze(FfiEyeGaze gaze) {
    if (g_driver_provider.hmd) {
        g_driver_provider.hmd->SetEyeGaze(gaze);
    }
}

void SetChaperoneArea(float areaWidth, float areaHeight) {
    _SetChaperoneArea(areaWidth, areaHeight);
}
