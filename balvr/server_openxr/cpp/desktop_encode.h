#pragma once

#include "balvr_server/bindings.h"

// Settings of the desktop stream encoding on this thread, or null outside a desktop stream.
// Settings_Instance() returns these while a desktop encoder runs, so each stream's encoder sees
// its own picture size and rate.
const Settings* desktop_session_settings();
