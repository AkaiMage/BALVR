#include "FakeViveTracker.h"

#include "Logger.h"
#include "Paths.h"
#include "Utils.h"
#include "bindings.h"
#include "ViveTrackerProxy.h"

FakeViveTracker::FakeViveTracker(uint64_t deviceID)
    : TrackedDevice(deviceID, vr::TrackedDeviceClass_GenericTracker) { }

bool FakeViveTracker::activate() {
    Debug("FakeViveTracker::Activate");

    const char* name;
    if (this->device_id == BODY_CHEST_ID) {
        name = "BALVR/tracker/chest";
    } else if (this->device_id == BODY_HIPS_ID) {
        name = "BALVR/tracker/waist";
    } else if (this->device_id == BODY_LEFT_FOOT_ID) {
        name = "BALVR/tracker/left_foot";
    } else if (this->device_id == BODY_RIGHT_FOOT_ID) {
        name = "BALVR/tracker/right_foot";
    } else if (this->device_id == BODY_LEFT_KNEE_ID) {
        name = "BALVR/tracker/left_knee";
    } else if (this->device_id == BODY_RIGHT_KNEE_ID) {
        name = "BALVR/tracker/right_knee";
    } else if (this->device_id == BODY_LEFT_ELBOW_ID) {
        name = "BALVR/tracker/left_elbow";
    } else if (this->device_id == BODY_RIGHT_ELBOW_ID) {
        name = "BALVR/tracker/right_elbow";
    } else {
        name = "BALVR/tracker/unknown";
    }
    SetViveTrackerProperties(
        this->prop_container, "BALVRTrackerCustom", get_serial_number().c_str(), name
    );
    return true;
}

void FakeViveTracker::OnPoseUpdated(uint64_t targetTimestampNs, const FfiDeviceMotion* motion) {
    if (!this->is_activated()) {
        return;
    }

    bool tracked = motion != nullptr;

    auto pose = vr::DriverPose_t {};
    pose.poseIsValid = tracked;
    pose.deviceIsConnected = tracked;
    pose.result = tracked ? vr::TrackingResult_Running_OK : vr::TrackingResult_Uninitialized;

    pose.qWorldFromDriverRotation = HmdQuaternion_Init(1, 0, 0, 0);
    pose.qDriverFromHeadRotation = HmdQuaternion_Init(1, 0, 0, 0);

    if (motion != nullptr) {
        pose.qRotation = HmdQuaternion_Init(
            motion->pose.orientation.w,
            motion->pose.orientation.x,
            motion->pose.orientation.y,
            motion->pose.orientation.z
        );

        pose.vecPosition[0] = motion->pose.position[0];
        pose.vecPosition[1] = motion->pose.position[1];
        pose.vecPosition[2] = motion->pose.position[2];
    }

    this->submit_pose(pose);
}
