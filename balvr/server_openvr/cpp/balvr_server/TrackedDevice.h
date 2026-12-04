#pragma once

#include "bindings.h"
#include "openvr_driver_wrap.h"
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <map>
#include <mutex>
#include <optional>

enum class RegistrationResult : uint8_t {
    Active,
    PendingActivation,
    FailedToAdd,
};

enum class ActivationState {
    Pending,
    Active,
    Failed,
    Deactivated,
};

class TrackedDevice : vr::ITrackedDeviceServerDriver {
public:
    vr::TrackedDeviceIndex_t object_id = vr::k_unTrackedDeviceIndexInvalid;
    vr::PropertyContainerHandle_t prop_container = vr::k_ulInvalidPropertyContainer;
    vr::DriverPose_t last_pose;

    RegistrationResult register_device(bool await_activation);
    void set_prop(FfiOpenvrProperty prop);
    // Whether SteamVR activated the device. Synchronizes with Activate(), which runs on a SteamVR
    // thread, so object_id and prop_container are safe to read afterwards.
    bool is_activated();
    // Waits up to timeout for Activate() to leave Pending. Returns true iff state is Active.
    bool wait_for_activation(std::chrono::milliseconds timeout);

protected:
    uint64_t device_id;
    vr::ETrackedDeviceClass device_class;

    TrackedDevice(uint64_t device_id, vr::ETrackedDeviceClass device_class);
    std::string get_serial_number();
    void submit_pose(vr::DriverPose_t pose);
    virtual bool activate() = 0;
    virtual void* get_component(const char*) = 0;

private:
    std::atomic<ActivationState> activation_state{ ActivationState::Pending };
    std::mutex activation_mutex = {};
    std::condition_variable activation_condvar = {};

    // ITrackedDeviceServerDriver
    vr::EVRInitError Activate(vr::TrackedDeviceIndex_t object_id) final;
    void Deactivate() final {
        {
            auto guard = std::lock_guard<std::mutex>(this->activation_mutex);
            this->object_id = vr::k_unTrackedDeviceIndexInvalid;
            this->prop_container = vr::k_ulInvalidPropertyContainer;
            this->activation_state.store(ActivationState::Deactivated, std::memory_order_release);
        }
        this->activation_condvar.notify_all();
    }
    void EnterStandby() final { }
    void* GetComponent(const char* component_name_and_version) final {
        return get_component(component_name_and_version);
    }
    void DebugRequest(const char*, char* buffer, uint32_t buffer_size) final {
        if (buffer_size >= 1)
            buffer[0] = 0;
    }
    vr::DriverPose_t GetPose() final { return this->last_pose; }
};
