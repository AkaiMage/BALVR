#include "PoseHistory.h"
#include "Logger.h"
#include "Utils.h"
#include "include/openvr_math.h"
#include <mutex>
#include <optional>

// A submitted frame was rendered from a recent pose, so matches older than this
// are stale no matter how well the rotation agrees.
static constexpr uint64_t MATCH_WINDOW_NS = 250000000;

PoseHistory::TrackingHistoryFrame PoseHistory::BuildFrame(size_t idx) const {
    return TrackingHistoryFrame{ m_timestamps[idx], m_motions[idx], m_fullMatrices[idx] };
}

void PoseHistory::OnPoseUpdated(uint64_t targetTimestampNs, FfiDeviceMotion motion) {
    vr::HmdMatrix34_t rotationMatrix;
    HmdMatrix_QuatToMat(
        motion.pose.orientation.w,
        motion.pose.orientation.x,
        motion.pose.orientation.y,
        motion.pose.orientation.z,
        &rotationMatrix
    );

    std::unique_lock<std::mutex> lock(m_mutex);
    if (!m_transformIdentity) {
        rotationMatrix = vrmath::matMul33(m_transform, rotationMatrix);
    }

    if (m_count > 0) {
        const size_t newest = (m_head + m_count - 1) & kRingMask;
        if (m_timestamps[newest] == targetTimestampNs) {
            return;
        }
    }

    const size_t writeIdx = (m_head + m_count) & kRingMask;
    m_timestamps[writeIdx] = targetTimestampNs;
    m_motions[writeIdx] = motion;
    m_fullMatrices[writeIdx] = rotationMatrix;
    float* r = m_rot3x3[writeIdx];
    r[0] = rotationMatrix.m[0][0];
    r[1] = rotationMatrix.m[0][1];
    r[2] = rotationMatrix.m[0][2];
    r[3] = rotationMatrix.m[1][0];
    r[4] = rotationMatrix.m[1][1];
    r[5] = rotationMatrix.m[1][2];
    r[6] = rotationMatrix.m[2][0];
    r[7] = rotationMatrix.m[2][1];
    r[8] = rotationMatrix.m[2][2];

    if (m_count < kMaxEntries) {
        ++m_count;
    } else {
        m_head = (m_head + 1) & kRingMask;
    }
}

std::optional<PoseHistory::TrackingHistoryFrame>
PoseHistory::GetBestPoseMatch(const vr::HmdMatrix34_t& pose) const {
    const float target[9] = {
        pose.m[0][0], pose.m[0][1], pose.m[0][2],
        pose.m[1][0], pose.m[1][1], pose.m[1][2],
        pose.m[2][0], pose.m[2][1], pose.m[2][2],
    };

    std::unique_lock<std::mutex> lock(m_mutex);
    if (m_count == 0) {
        Debug("PoseHistory::GetBestPoseMatch: No pose matched.");
        return {};
    }

    // The buffer holds about 1.7 seconds of tracking, so sweeping the head back
    // over an orientation it recently held leaves several entries matching
    // equally well. Search newest first so a tie resolves to the most recent
    // entry, and stop at the window bound.
    size_t idx = (m_head + m_count - 1) & kRingMask;
    const uint64_t newestTimestampNs = m_timestamps[idx];
    float minDiff = 100000.0f;
    size_t bestIdx = idx;

    for (size_t step = 0; step < m_count; ++step) {
        if (newestTimestampNs - m_timestamps[idx] > MATCH_WINDOW_NS) {
            break;
        }
        const float* r = m_rot3x3[idx];
        float distance = 0.0f;
        for (int k = 0; k < 9; ++k) {
            const float d = r[k] - target[k];
            distance += d * d;
        }
        if (minDiff > distance) {
            bestIdx = idx;
            minDiff = distance;
            if (distance < 1e-10f) {
                break;
            }
        }
        idx = (idx - 1) & kRingMask;
    }
    return BuildFrame(bestIdx);
}

std::optional<PoseHistory::TrackingHistoryFrame> PoseHistory::GetPoseAt(uint64_t timestampNs
) const {
    std::unique_lock<std::mutex> lock(m_mutex);
    size_t idx = (m_head + m_count - 1) & kRingMask;
    for (size_t step = 0; step < m_count; ++step) {
        if (m_timestamps[idx] == timestampNs) {
            return BuildFrame(idx);
        }
        idx = (idx - 1) & kRingMask;
    }

    Debug("PoseHistory::GetPoseAt: No pose matched.");
    return {};
}

std::optional<PoseHistory::TrackingHistoryFrame> PoseHistory::GetLatestPose() const {
    std::unique_lock<std::mutex> lock(m_mutex);
    if (m_count == 0) {
        return {};
    }
    return BuildFrame((m_head + m_count - 1) & kRingMask);
}

void PoseHistory::SetTransform(const vr::HmdMatrix34_t& transform) {
    std::unique_lock<std::mutex> lock(m_mutex);
    m_transform = transform;

    for (int i = 0; i < 3; ++i) {
        for (int j = 0; j < 3; ++j) {
            if (transform.m[i][j] != (i == j ? 1 : 0)) {
                m_transformIdentity = false;
                return;
            }
        }
    }
    m_transformIdentity = true;
}
