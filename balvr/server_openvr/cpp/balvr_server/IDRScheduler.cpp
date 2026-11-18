#include "IDRScheduler.h"

#include "Utils.h"
#include <mutex>

IDRScheduler::IDRScheduler() { }

IDRScheduler::~IDRScheduler() { }

void IDRScheduler::OnStreamStart() {
    std::unique_lock lock(m_mutex);
    m_minIDRFrameInterval = std::chrono::milliseconds(Settings_Instance()->m_minimumIdrIntervalMs);
    m_lastIDR.reset();
    m_scheduled = true;
}

void IDRScheduler::InsertIDR() {
    std::unique_lock lock(m_mutex);
    m_scheduled = true;
}

bool IDRScheduler::CheckIDRInsertion() {
    std::unique_lock lock(m_mutex);
    if (!m_scheduled) {
        return false;
    }
    const auto now = std::chrono::steady_clock::now();
    if (m_lastIDR && now - *m_lastIDR < m_minIDRFrameInterval) {
        return false;
    }
    m_scheduled = false;
    m_lastIDR = now;
    return true;
}

bool IDRScheduler::IsScheduled() {
    std::unique_lock lock(m_mutex);
    return m_scheduled;
}
