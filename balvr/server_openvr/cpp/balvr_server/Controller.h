#pragma once

#include "BALVR-common/packet_types.h"
#include "TrackedDevice.h"
#include "openvr_driver_wrap.h"
#include <map>
#include <optional>

class Controller : public TrackedDevice {
public:
    Controller(uint64_t deviceID, vr::EVRSkeletalTrackingLevel skeletonLevel);
    virtual ~Controller() {};
    void RegisterButton(uint64_t id);
    void SetButton(uint64_t id, FfiButtonValue value);
    bool OnPoseUpdate(uint64_t targetTimestampNs, float predictionS, FfiHandData handData);

private:
    static const int SKELETON_BONE_COUNT = 31;
    static const int ANIMATION_FRAME_COUNT = 15;

    std::map<uint64_t, vr::VRInputComponentHandle_t> m_buttonHandles;
    // Cached finger scalar handles (index, middle, ring, pinky) to avoid per-packet std::map lookups.
    vr::VRInputComponentHandle_t m_fingerHandles[4] = {
        vr::k_ulInvalidInputComponentHandle,
        vr::k_ulInvalidInputComponentHandle,
        vr::k_ulInvalidInputComponentHandle,
        vr::k_ulInvalidInputComponentHandle,
    };

    vr::VRInputComponentHandle_t m_compHaptic;
    vr::VRInputComponentHandle_t m_compSkeleton = vr::k_ulInvalidInputComponentHandle;
    vr::EVRSkeletalTrackingLevel m_skeletonLevel;

    std::optional<uint64_t> m_poseTargetTimestampNs;

    // These variables are used for controller hand animation
    // todo: move to rust
    struct TouchTransition {
        bool from = false;
        bool target = false;
        float progress = 0.0f;

        bool setTarget(bool next) {
            if (target == next) {
                return false;
            }
            target = next;
            return true;
        }

        bool isAnimating() const { return from != target; }

        void advance(float step) {
            if (from != target) {
                progress += step;
                if (progress > 1.0f) {
                    progress = 0.0f;
                    from = target;
                }
            } else {
                progress = 0.0f;
            }
        }
    };

    TouchTransition m_thumbTouch;
    TouchTransition m_triggerTouch;
    float m_triggerValue = 0;
    float m_gripValue = 0;
    bool m_skeletonDirty = true;

    vr::VRInputComponentHandle_t getHapticComponent();
    void GetBoneTransform(bool withController, vr::VRBoneTransform_t outBoneTransform[]);

    // TrackedDevice
    bool activate() final;
    void* get_component([[maybe_unused]] const char* component_name_and_version) final {
        return nullptr;
    }
};
