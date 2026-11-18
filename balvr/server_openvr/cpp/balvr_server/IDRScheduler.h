#pragma once

#include "bindings.h"
#include <chrono>
#include <optional>
#include <mutex>
#include <stdint.h>

class IDRScheduler {
public:
    IDRScheduler();
    ~IDRScheduler();

    void OnStreamStart();
    void InsertIDR();

    bool CheckIDRInsertion();

    // A key frame is owed and not yet handed out by CheckIDRInsertion.
    bool IsScheduled();

private:
    std::optional<std::chrono::steady_clock::time_point> m_lastIDR;
    bool m_scheduled = false;
    std::mutex m_mutex;
    std::chrono::milliseconds m_minIDRFrameInterval{100};
};
