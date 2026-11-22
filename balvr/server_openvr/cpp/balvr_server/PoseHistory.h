#pragma once

#include "BALVR-common/packet_types.h"
#include "openvr_driver_wrap.h"

#include <cstdint>
#include <mutex>
#include <optional>

class PoseHistory {
public:
    struct TrackingHistoryFrame {
        uint64_t targetTimestampNs;
        FfiDeviceMotion motion;
        vr::HmdMatrix34_t rotationMatrix;
    };

    void OnPoseUpdated(uint64_t targetTimestampNs, FfiDeviceMotion motion);

    std::optional<TrackingHistoryFrame> GetBestPoseMatch(const vr::HmdMatrix34_t& pose) const;
    // Return the most recent pose known at the given timestamp
    std::optional<TrackingHistoryFrame> GetPoseAt(uint64_t timestampNs) const;
    // The newest pose held. Reprojection targets it, and a reprojected frame is
    // stamped with its timestamp, so the target has to be a real buffer entry
    // for that stamp to resolve on the Rust side.
    std::optional<TrackingHistoryFrame> GetLatestPose() const;

    void SetTransform(const vr::HmdMatrix34_t& transform);

private:
    // Matches client's MAXIMUM_TRACKING_FRAMES (120 * 3); power-of-2 ring capacity for bitmasking.
    static constexpr size_t kMaxEntries = 120 * 3;
    static constexpr size_t kRingCap = 512;
    static constexpr size_t kRingMask = kRingCap - 1;

    TrackingHistoryFrame BuildFrame(size_t idx) const;

    mutable std::mutex m_mutex;
    // Structure-of-Arrays (SoA) ring: hot search fields (timestamps + 3x3 rotation) are packed
    // contiguously without loading the 64-byte FfiDeviceMotion until the winning slot is found.
    uint64_t m_timestamps[kRingCap]{};
    float m_rot3x3[kRingCap][9]{};
    FfiDeviceMotion m_motions[kRingCap]{};
    vr::HmdMatrix34_t m_fullMatrices[kRingCap]{};
    size_t m_head = 0; // oldest entry when m_count > 0
    size_t m_count = 0;

    vr::HmdMatrix34_t m_transform
        = { { { 1.0, 0.0, 0.0, 0.0 }, { 0.0, 1.0, 0.0, 0.0 }, { 0.0, 0.0, 1.0, 0.0 } } };
    bool m_transformIdentity = true;
};
