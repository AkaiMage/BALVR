#include "HMD.h"

#include "Controller.h"
#include "Logger.h"
#include "Paths.h"
#include "PoseHistory.h"
#include "Utils.h"
#include "ViveTrackerProxy.h"
#include "bindings.h"
#include <cfloat>
#include <memory>

#ifdef _WIN32
#include "platform/win32/CEncoder.h"
#elif __APPLE__
#include "platform/macos/CEncoder.h"
#endif

Hmd::Hmd()
    : TrackedDevice(
          HEAD_ID,
          Settings_Instance()->m_trackingRefOnly ? vr::TrackedDeviceClass_TrackingReference
                                                 : vr::TrackedDeviceClass_HMD
      ) {
    Debug("Hmd::constructor");

    auto dummy_fov = FfiFov { -1.0, 1.0, 1.0, -1.0 };
    auto dummy_pose = FfiPose { { 0, 0, 0, 1 }, { 0, 0, 0 } };
    auto dummy_m_viewParams = FfiViewParams { dummy_pose, dummy_fov };

    this->m_viewParams[0] = dummy_m_viewParams;
    this->m_viewParams[1] = dummy_m_viewParams;

    m_poseHistory = std::make_shared<PoseHistory>();

    if (Settings_Instance()->m_enableViveTrackerProxy) {
        m_viveTrackerProxy = std::make_unique<ViveTrackerProxy>(*this);
        if (!vr::VRServerDriverHost()->TrackedDeviceAdded(
                m_viveTrackerProxy->GetSerialNumber(),
                vr::TrackedDeviceClass_GenericTracker,
                m_viveTrackerProxy.get()
            )) {
            Warn("Failed to register Vive tracker");
        }
    }
}

Hmd::~Hmd() {
    Debug("Hmd::destructor");
    ShutdownRuntime();

#ifdef _WIN32
    if (m_encoder) {
        Debug("Hmd::~Hmd(): Stopping encoder...\n");
        m_encoder->Stop();
        m_encoder.reset();
    }

    if (m_D3DRender) {
        m_D3DRender->Shutdown();
        m_D3DRender.reset();
    }
#endif
}

bool Hmd::activate() {
    Debug("Hmd::Activate");

    auto vr_properties = vr::VRProperties();

    SetOpenvrProps((void*)this, this->device_id);

#if !defined(_WIN32) && !defined(__APPLE__)
    // The property has no type suffix in the header, so the generated key
    // enum cannot name it and it is set here instead of the props path.
    vr_properties->SetBoolProperty(
        this->prop_container, vr::Prop_Hmd_AllowsClientToControlTextureIndex, true
    );
#endif

    vr_properties->SetFloatProperty(
        this->prop_container,
        vr::Prop_DisplayFrequency_Float,
        static_cast<float>(Settings_Instance()->m_refreshRate)
    );

    // Tell SteamVR this display can run at several rates and change between them at runtime.
    // Without these it lists only DisplayFrequency and the compositor reads that once at launch;
    // with them the picker lists the rates and the compositor follows a pick while running.
    {
        const auto multiError = vr_properties->SetBoolProperty(
            this->prop_container, vr::Prop_DisplaySupportsMultipleFramerates_Bool, true
        );
        const auto ratesError = AdvertiseOfferedRefreshRates();
        const auto runtimeError = vr_properties->SetBoolProperty(
            this->prop_container, vr::Prop_DisplaySupportsRuntimeFramerateChange_Bool, true
        );
        if (multiError != vr::TrackedProp_Success || ratesError != vr::TrackedProp_Success
            || runtimeError != vr::TrackedProp_Success) {
            Warn("Could not advertise the refresh rates to SteamVR: multi-framerate=%d rates=%d "
                 "runtime-change=%d\n",
                 static_cast<int>(multiError),
                 static_cast<int>(ratesError),
                 static_cast<int>(runtimeError));
        }
    }

    vr::VRDriverInput()->CreateBooleanComponent(this->prop_container, "/proximity", &m_proximity);

    // SteamVR serves XR_EXT_eye_gaze_interaction from this component. Its path must be
    // /eyetracking. The property comes from the session settings, set above.
    vr::ETrackedPropertyError eyeGazePropError = vr::TrackedProp_Success;
    if (vr_properties->GetBoolProperty(
            this->prop_container, vr::Prop_SupportsXrEyeGazeInteraction_Bool, &eyeGazePropError
        )
        && m_eyeTracking == vr::k_ulInvalidInputComponentHandle) {
        const auto error = vr::VRDriverInput()->CreateEyeTrackingComponent(
            this->prop_container, "/eyetracking", &m_eyeTracking
        );
        if (error != vr::VRInputError_None) {
            Warn("Could not create the SteamVR eye tracking component: %d\n", static_cast<int>(error));
            m_eyeTracking = vr::k_ulInvalidInputComponentHandle;
        }
    }

    HmdMatrix_SetIdentity(&m_eyeToHeadLeft);
    HmdMatrix_SetIdentity(&m_eyeToHeadRight);

    if (m_lifecycleState == HmdLifecycleState::Unactivated) {
        if (this->device_class == vr::TrackedDeviceClass_HMD) {
#ifdef _WIN32
            auto d3dRender = std::make_shared<CD3DRender>();

            // Use the same adapter as vrcompositor uses. If another adapter is used, vrcompositor
            // says "failed to open shared texture" and then crashes. It seems vrcompositor selects
            // always(?) first adapter. vrcompositor may use Intel iGPU when user sets it as primary
            // adapter. I don't know what happens on laptop which support optimus.
            // Prop_GraphicsAdapterLuid_Uint64 is only for redirect display and is ignored on direct
            // mode driver. So we can't specify an adapter for vrcompositor. m_nAdapterIndex is set
            // 0 on the dashboard.
            if (!d3dRender->Initialize(Settings_Instance()->m_nAdapterIndex)) {
                Error(
                    "Could not create graphics device for adapter %d.",
                    Settings_Instance()->m_nAdapterIndex
                );
                return false;
            }

            int32_t nDisplayAdapterIndex;
            if (!d3dRender->GetAdapterInfo(&nDisplayAdapterIndex, m_adapterName)) {
                Error("Failed to get primary adapter info!\n");
                return false;
            }

            Info("Using %ls as primary graphics adapter.\n", m_adapterName.c_str());
            Info("OSVer: %ls\n", GetWindowsOSVersion().c_str());

            m_D3DRender = std::move(d3dRender);
            m_directModeComponent
                = std::make_shared<OvrDirectModeComponent>(m_D3DRender, m_poseHistory);
#elif __linux__
            m_directModeComponent = std::make_shared<OvrDirectModeComponent>(m_poseHistory);
#endif
        }

        m_lifecycleState = HmdLifecycleState::BaseReady;
        DriverReadyIdle(this->device_class == vr::TrackedDeviceClass_HMD);
    }

    if (this->device_class == vr::TrackedDeviceClass_HMD) {
        vr::VREvent_Data_t eventData;
        eventData.ipd = { 0.063 };
        vr::VRServerDriverHost()->VendorSpecificEvent(
            this->object_id, vr::VREvent_IpdChanged, eventData, 0
        );
    }

    return true;
}

void* Hmd::get_component(const char* component_name_and_version) {
    Debug("Hmd::GetComponent %s", component_name_and_version);

    // NB: "this" pointer needs to be statically cast to point to the correct vtable

    auto name_and_vers = std::string(component_name_and_version);
    if (name_and_vers == vr::IVRDisplayComponent_Version) {
        return (vr::IVRDisplayComponent*)this;
    }

#ifndef __APPLE__
    if (name_and_vers == vr::IVRDriverDirectModeComponent_Version) {
        return m_directModeComponent.get();
    }
#endif

    return nullptr;
}

void Hmd::OnPoseUpdated(uint64_t targetTimestampNs, FfiDeviceMotion motion) {
    Debug("Hmd::OnPoseUpdated");

    if (this->object_id == vr::k_unTrackedDeviceIndexInvalid) {
        return;
    }
    auto pose = vr::DriverPose_t {};
    pose.poseIsValid = true;
    pose.result = vr::TrackingResult_Running_OK;
    pose.deviceIsConnected = true;

    pose.qWorldFromDriverRotation = HmdQuaternion_Init(1, 0, 0, 0);
    pose.qDriverFromHeadRotation = HmdQuaternion_Init(1, 0, 0, 0);

    pose.qRotation = HmdQuaternion_Init(
        motion.pose.orientation.w,
        motion.pose.orientation.x,
        motion.pose.orientation.y,
        motion.pose.orientation.z
    );

    pose.vecPosition[0] = motion.pose.position[0];
    pose.vecPosition[1] = motion.pose.position[1];
    pose.vecPosition[2] = motion.pose.position[2];

    this->submit_pose(pose);

    m_poseHistory->OnPoseUpdated(targetTimestampNs, motion);

    if (m_viveTrackerProxy)
        m_viveTrackerProxy->update();
}

// The rates SteamVR's refresh rate picker lists: what the last connected client supports, or a
// default list until one has connected. A connection still falls back to the closest rate the
// headset supports for a rate it does not.
vr::ETrackedPropertyError Hmd::AdvertiseOfferedRefreshRates() {
    constexpr unsigned int kMaxRates = 32;
    float rates[kMaxRates];
    const unsigned int count = GetOfferedRefreshRates(rates, kMaxRates);
    if (count == 0) {
        // Nothing to offer: leave what SteamVR already has.
        return vr::TrackedProp_Success;
    }

    return vr::VRProperties()->SetProperty(
        this->prop_container,
        vr::Prop_DisplayAvailableFrameRates_Float_Array,
        rates,
        count * sizeof(float),
        vr::k_unFloatPropertyTag
    );
}

// Tells SteamVR the rate in Settings_Instance() and puts it in its refresh rate picker, so the
// compositor and the picker agree with what is streamed.
void Hmd::AdvertiseRefreshRate() {
    const float refreshRate = static_cast<float>(Settings_Instance()->m_refreshRate);
    auto vr_properties = vr::VRProperties();

    vr::ETrackedPropertyError readError = vr::TrackedProp_Success;
    const float before = vr_properties->GetFloatProperty(
        this->prop_container, vr::Prop_DisplayFrequency_Float, &readError
    );
    vr_properties->SetFloatProperty(
        this->prop_container, vr::Prop_DisplayFrequency_Float, refreshRate
    );
    const float after = vr_properties->GetFloatProperty(
        this->prop_container, vr::Prop_DisplayFrequency_Float, &readError
    );
    Info(
        "Hmd::AdvertiseRefreshRate: Prop_DisplayFrequency_Float was %.2f Hz, negotiated %.2f Hz, "
        "reads back %.2f Hz (read error %d)\n",
        before,
        refreshRate,
        after,
        static_cast<int>(readError)
    );

    // The client that just connected may support other rates than the list the picker was given
    // at launch.
    const auto ratesError = AdvertiseOfferedRefreshRates();
    if (ratesError != vr::TrackedProp_Success) {
        Warn("Hmd::AdvertiseRefreshRate: could not update the offered refresh rates (error %d)\n",
             static_cast<int>(ratesError));
    }

#if !defined(_WIN32) && !defined(__APPLE__)
    // One frame period. A streamed display has no measured panel latency to
    // put here. BALVR compensates streaming latency in its own tracking path,
    // so link latency deliberately is not folded in.
    vr_properties->SetFloatProperty(
        this->prop_container, vr::Prop_SecondsFromVsyncToPhotons_Float, 1.0f / refreshRate
    );
#endif

    PublishRefreshRate(refreshRate);
}

// The video encoder copies the refresh rate when it is built, so a rate that changed since it was
// built needs a new one.
void Hmd::RebuildEncoderForRefreshRate() {
#ifdef _WIN32
    const int refreshRate = Settings_Instance()->m_refreshRate;
    if (m_encoder && m_encoderRefreshRate != refreshRate) {
        Info(
            "Hmd::RebuildEncoderForRefreshRate: refresh rate changed %d -> %d Hz, recreating video "
            "encoder\n",
            m_encoderRefreshRate,
            refreshRate
        );
        if (m_encoder->RecreateVideoEncoder(m_D3DRender)) {
            m_encoderRefreshRate = refreshRate;
        } else {
            Warn("Hmd::RebuildEncoderForRefreshRate: video encoder not recreated, still at %d Hz\n",
                 m_encoderRefreshRate);
        }
    }
#elif defined(__linux__)
    // The encoder pipeline reads the rate when it is created. Reset it the way a new connection
    // does.
    if (m_directModeComponent) {
        m_directModeComponent->RequestEncoderReset();
    }
#endif
}

void Hmd::ChangeRefreshRate() {
    Debug("Hmd::ChangeRefreshRate");

    AdvertiseRefreshRate();
    RebuildEncoderForRefreshRate();
}

void Hmd::RebuildEncoderForStreamSettings() {
    const auto* settings = Settings_Instance();
    const bool streamChanged = settings->m_streamGeneration != m_builtStreamGeneration;
    const bool frameChanged = settings->m_framePipelineGeneration != m_builtFramePipelineGeneration;
    if (!streamChanged && !frameChanged) {
        return;
    }

    if (m_lifecycleState != HmdLifecycleState::StreamReady) {
        // StartStreaming records the generations when it builds the encoder.
        return;
    }

    Info(
        "Hmd::RebuildEncoderForStreamSettings: stream %llu -> %llu, frame pipeline %llu -> %llu\n",
        m_builtStreamGeneration,
        settings->m_streamGeneration,
        m_builtFramePipelineGeneration,
        settings->m_framePipelineGeneration
    );

#ifdef _WIN32
    if (m_encoder && m_encoder->RecreateVideoEncoder(m_D3DRender, frameChanged)) {
        m_builtStreamGeneration = settings->m_streamGeneration;
        m_builtFramePipelineGeneration = settings->m_framePipelineGeneration;
        m_encoderRefreshRate = settings->m_refreshRate;
    } else if (m_encoder) {
        Warn("Hmd::RebuildEncoderForStreamSettings: video encoder was not recreated\n");
    }
#elif defined(__linux__)
    // The encoder pipeline reads settings when it is created. Reset it the way a new connection
    // does. The composition target is recreated with that encoder.
    if (m_directModeComponent) {
        m_directModeComponent->RequestEncoderReset();
    }
    m_builtStreamGeneration = settings->m_streamGeneration;
    m_builtFramePipelineGeneration = settings->m_framePipelineGeneration;
#else
    m_builtStreamGeneration = settings->m_streamGeneration;
    m_builtFramePipelineGeneration = settings->m_framePipelineGeneration;
#endif
}

bool Hmd::StartStreaming() {
    Debug("Hmd::StartStreaming");

    // The refresh rate is negotiated per connection and is not part of the SteamVR restart hash,
    // so it can differ from the value advertised in activate().
    AdvertiseRefreshRate();

    vr::VRDriverInput()->UpdateBooleanComponent(m_proximity, true, 0.0);

    if (m_lifecycleState == HmdLifecycleState::StreamReady) {
#ifdef _WIN32
        RebuildEncoderForRefreshRate();
#endif
        // A later connection can carry new encoder settings. The first connection builds them
        // below and records the generations there.
        RebuildEncoderForStreamSettings();
#ifdef _WIN32
        if (m_encoder) {
            m_encoder->OnStreamStart();
        }
#endif
        return true;
    }

    // Spin up a separate thread to handle the overlapped encoding/transmit step.
    if (this->device_class == vr::TrackedDeviceClass_HMD) {
#ifdef _WIN32
        // When early_hmd_initialization is false, InitializeStreaming() registers the HMD and
        // immediately calls StartStreaming() before SteamVR has finished invoking Hmd::Activate()
        // on its own thread. Wait on TrackedDevice's activation condvar (which synchronizes-with
        // Activate()'s release store) instead of polling non-atomic shared_ptrs.
        if (!this->wait_for_activation(std::chrono::milliseconds(5000)) || !m_D3DRender
            || !m_D3DRender->GetDevice() || !m_directModeComponent) {
            Error("Cannot start streaming before the HMD D3D11 device is activated.\n");
            vr::VRDriverInput()->UpdateBooleanComponent(m_proximity, false, 0.0);
            return false;
        }
        m_encoder = std::make_shared<CEncoder>();
        try {
            m_encoder->Initialize(m_D3DRender);
            if (m_hasViewParams) {
                auto left_transform = pose_to_mat(m_viewParams[0].pose);
                auto right_transform = pose_to_mat(m_viewParams[1].pose);
                auto left_proj = fov_to_tangents(m_viewParams[0].fov);
                auto right_proj = fov_to_tangents(m_viewParams[1].fov);
                m_encoder->SetViewParams(left_proj, left_transform, right_proj, right_transform);
            }
            m_encoder->OnStreamStart();
            m_encoder->Start();
        } catch (const std::exception& e) {
            Error(
                "Your GPU does not meet the requirements for video encoding. %s %s\n%s %s\n",
                "If you get this error after changing some settings, you can revert them by",
                "deleting the file \"session.json\" in the installation folder.",
                "Failed to initialize CEncoder:",
                e.what()
            );
            m_encoder.reset();
            vr::VRDriverInput()->UpdateBooleanComponent(m_proximity, false, 0.0);
            return false;
        }
        m_directModeComponent->SetEncoder(m_encoder);
        m_encoderRefreshRate = Settings_Instance()->m_refreshRate;
        m_builtStreamGeneration = Settings_Instance()->m_streamGeneration;
        m_builtFramePipelineGeneration = Settings_Instance()->m_framePipelineGeneration;

#elif __APPLE__
        m_encoder = std::make_shared<CEncoder>();
        m_encoder->OnStreamStart();
#endif
    }

    m_builtStreamGeneration = Settings_Instance()->m_streamGeneration;
    m_builtFramePipelineGeneration = Settings_Instance()->m_framePipelineGeneration;
    m_lifecycleState = HmdLifecycleState::StreamReady;
    return true;
}

void Hmd::StopStreaming() {
    Debug("Hmd::StopStreaming");

    vr::VRDriverInput()->UpdateBooleanComponent(m_proximity, false, 0.0);
}

void Hmd::SetViewParams(const FfiViewParams params[2]) {
    Debug("Hmd::SetViewParams");

    this->m_viewParams[0] = params[0];
    this->m_viewParams[1] = params[1];
    this->m_hasViewParams = true;

    // The OpenXR spec defines the HMD position as the midpoint
    // between the eyes, so conversion to this is handled by the
    // client.
    auto left_transform = pose_to_mat(params[0].pose);
    auto right_transform = pose_to_mat(params[1].pose);
    vr::VRServerDriverHost()->SetDisplayEyeToHead(object_id, left_transform, right_transform);

    auto left_proj = fov_to_tangents(params[0].fov);
    auto right_proj = fov_to_tangents(params[1].fov);
    vr::VRServerDriverHost()->SetDisplayProjectionRaw(object_id, left_proj, right_proj);

#ifdef _WIN32
    if (m_encoder) {
        m_encoder->SetViewParams(left_proj, left_transform, right_proj, right_transform);
    }
#elif !defined(__APPLE__)
    // The direct mode component needs the FOV to build the reprojection. This
    // is the only path that delivers it, and without it the warp stays off
    // silently rather than failing.
    if (m_directModeComponent) {
        m_directModeComponent->SetViewParams(params);
    }
#endif

    // todo: check if this is still needed
    vr::VRServerDriverHost()->VendorSpecificEvent(
        object_id, vr::VREvent_LensDistortionChanged, {}, 0
    );
}

void Hmd::SetProximityState(bool headsetIsWorn) {
    vr::VRDriverInput()->UpdateBooleanComponent(m_proximity, headsetIsWorn, 0.0);
}

void Hmd::SetEyeGaze(const FfiEyeGaze& gaze) {
    if (m_eyeTracking == vr::k_ulInvalidInputComponentHandle) {
        return;
    }

    vr::VREyeTrackingData_t data {};
    data.bActive = gaze.active;
    data.bValid = gaze.valid;
    data.bTracked = gaze.valid;
    // The ray starts at the head origin, the midpoint between the eyes. The target is the fixation
    // point when the vergence distance is known, else one meter along the gaze.
    const float distance = gaze.valid && gaze.fixationDistance > 0.0f ? gaze.fixationDistance : 1.0f;
    for (int axis = 0; axis < 3; axis++) {
        data.vGazeTarget.v[axis] = gaze.valid ? gaze.direction[axis] * distance : 0.0f;
    }
    if (!gaze.valid) {
        data.vGazeTarget.v[2] = -1.0f;
    }
    vr::VRDriverInput()->UpdateEyeTrackingComponent(m_eyeTracking, &data, 0.0);
}

void Hmd::GetWindowBounds(int32_t* pnX, int32_t* pnY, uint32_t* pnWidth, uint32_t* pnHeight) {
    Debug(
        "Hmd::GetWindowBounds %dx%d - %dx%d\n",
        0,
        0,
        Settings_Instance()->m_renderWidth,
        Settings_Instance()->m_renderHeight
    );

    *pnX = 0;
    *pnY = 0;
    *pnWidth = Settings_Instance()->m_renderWidth;
    *pnHeight = Settings_Instance()->m_renderHeight;
}

bool Hmd::IsDisplayRealDisplay() { return false; }

void Hmd::GetRecommendedRenderTargetSize(uint32_t* pnWidth, uint32_t* pnHeight) {
    *pnWidth = Settings_Instance()->m_recommendedTargetWidth / 2;
    *pnHeight = Settings_Instance()->m_recommendedTargetHeight;
    Debug("Hmd::GetRecommendedRenderTargetSize %dx%d\n", *pnWidth, *pnHeight);
}

void Hmd::GetEyeOutputViewport(
    vr::EVREye eEye, uint32_t* pnX, uint32_t* pnY, uint32_t* pnWidth, uint32_t* pnHeight
) {
    *pnY = 0;
    *pnWidth = Settings_Instance()->m_renderWidth / 2;
    *pnHeight = Settings_Instance()->m_renderHeight;

    if (eEye == vr::Eye_Left) {
        *pnX = 0;
    } else {
        *pnX = Settings_Instance()->m_renderWidth / 2;
    }

    Debug("Hmd::GetEyeOutputViewport Eye=%d %dx%d %dx%d\n", eEye, *pnX, *pnY, *pnWidth, *pnHeight);
}

void Hmd::GetProjectionRaw(vr::EVREye eye, float* left, float* right, float* top, float* bottom) {
    auto proj = fov_to_tangents(this->m_viewParams[eye].fov);
    *left = proj.vTopLeft.v[0];
    *right = proj.vBottomRight.v[0];
    *top = proj.vTopLeft.v[1];
    *bottom = proj.vBottomRight.v[1];

    Debug("Hmd::GetProjectionRaw Eye=%d %f %f %f %f\n", eye, *left, *right, *top, *bottom);
}

vr::DistortionCoordinates_t Hmd::ComputeDistortion(vr::EVREye, float u, float v) {
    return { { u, v }, { u, v }, { u, v } };
}

bool Hmd::ComputeInverseDistortion(
    vr::HmdVector2_t* pResult, vr::EVREye, uint32_t, float fU, float fV
) {
    pResult->v[0] = fU;
    pResult->v[1] = fV;
    return true;
}
