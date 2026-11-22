#pragma once

#include <chrono>
#ifdef _WIN32
#pragma warning(disable : 4005)
#include <winsock2.h>
#pragma warning(default : 4005)
#include <d3d11.h>
#include <delayimp.h>
#include <stdint.h>
#include <string>
#include <vector>
#include <windows.h>
#include <wininet.h>
#include <wchar.h>
#include <ws2tcpip.h>
#define _USE_MATH_DEFINES
#include <versionhelpers.h>
#else
#include <arpa/inet.h>
#include <netinet/in.h>
#include <string.h>
#endif

#include <algorithm>
#include <cmath>
#include <math.h>

#include "BALVR-common/packet_types.h"
#include "openvr_driver_wrap.h"

const float DEG_TO_RAD = (float)(M_PI / 180.);
const double NS_PER_S = 1000000000.0;

// Get elapsed time in us from Unix Epoch
inline uint64_t GetTimestampUs() {
    auto duration = std::chrono::system_clock::now().time_since_epoch();
    return std::chrono::duration_cast<std::chrono::microseconds>(duration).count();
}

#ifdef _WIN32
inline std::wstring GetErrorStr(HRESULT hr) {
    wchar_t* s = NULL;
    std::wstring ret;
    FormatMessageW(
        FORMAT_MESSAGE_ALLOCATE_BUFFER | FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
        NULL,
        hr,
        MAKELANGID(LANG_NEUTRAL, SUBLANG_DEFAULT),
        (LPWSTR)&s,
        0,
        NULL
    );
    if (!s) {
        wchar_t fallback[11];
        swprintf_s(fallback, sizeof(fallback) / sizeof(*fallback), L"0x%08lX",
                   static_cast<unsigned long>(hr));
        return fallback;
    }
    ret = s;
    LocalFree(s);

    if (ret.size() >= 1 && ret[ret.size() - 1] == L'\n') {
        ret.erase(ret.size() - 1, 1);
    }
    if (ret.size() >= 1 && ret[ret.size() - 1] == L'\r') {
        ret.erase(ret.size() - 1, 1);
    }
    return ret;
}
#endif

inline vr::HmdQuaternion_t HmdQuaternion_Init(double w, double x, double y, double z) {
    vr::HmdQuaternion_t quat;
    quat.w = w;
    quat.x = x;
    quat.y = y;
    quat.z = z;
    return quat;
}

inline vr::HmdRect2_t fov_to_tangents(FfiFov fov) {
    auto proj_bounds = vr::HmdRect2_t {};
    proj_bounds.vTopLeft.v[0] = tanf(fov.left);
    proj_bounds.vBottomRight.v[0] = tanf(fov.right);
    proj_bounds.vTopLeft.v[1] = tanf(fov.down);
    proj_bounds.vBottomRight.v[1] = tanf(fov.up);

    return proj_bounds;
}

inline vr::HmdMatrix34_t pose_to_mat(FfiPose pose) {
    FfiQuat o = pose.orientation;

    vr::HmdMatrix34_t mat = {};

    mat.m[0][0] = 1.0f - 2.0f * (o.y * o.y + o.z * o.z);
    mat.m[0][1] = 2.0f * (o.x * o.y - o.w * o.z);
    mat.m[0][2] = 2.0f * (o.x * o.z + o.w * o.y);
    mat.m[1][0] = 2.0f * (o.x * o.y + o.w * o.z);
    mat.m[1][1] = 1.0f - 2.0f * (o.x * o.x + o.z * o.z);
    mat.m[1][2] = 2.0f * (o.y * o.z - o.w * o.x);
    mat.m[2][0] = 2.0f * (o.x * o.z - o.w * o.y);
    mat.m[2][1] = 2.0f * (o.y * o.z + o.w * o.x);
    mat.m[2][2] = 1.0f - 2.0f * (o.x * o.x + o.y * o.y);

    mat.m[0][3] = pose.position[0];
    mat.m[1][3] = pose.position[1];
    mat.m[2][3] = pose.position[2];

    return mat;
}

inline void HmdMatrix_SetIdentity(vr::HmdMatrix34_t* pMatrix) {
    pMatrix->m[0][0] = 1.f;
    pMatrix->m[0][1] = 0.f;
    pMatrix->m[0][2] = 0.f;
    pMatrix->m[0][3] = 0.f;
    pMatrix->m[1][0] = 0.f;
    pMatrix->m[1][1] = 1.f;
    pMatrix->m[1][2] = 0.f;
    pMatrix->m[1][3] = 0.f;
    pMatrix->m[2][0] = 0.f;
    pMatrix->m[2][1] = 0.f;
    pMatrix->m[2][2] = 1.f;
    pMatrix->m[2][3] = 0.f;
}

inline void
HmdMatrix_QuatToMat(double w, double x, double y, double z, vr::HmdMatrix34_t* pMatrix) {
    pMatrix->m[0][0] = (float)(1.0f - 2.0f * y * y - 2.0f * z * z);
    pMatrix->m[0][1] = (float)(2.0f * x * y - 2.0f * z * w);
    pMatrix->m[0][2] = (float)(2.0f * x * z + 2.0f * y * w);
    pMatrix->m[0][3] = (float)(0.0f);
    pMatrix->m[1][0] = (float)(2.0f * x * y + 2.0f * z * w);
    pMatrix->m[1][1] = (float)(1.0f - 2.0f * x * x - 2.0f * z * z);
    pMatrix->m[1][2] = (float)(2.0f * y * z - 2.0f * x * w);
    pMatrix->m[1][3] = (float)(0.0f);
    pMatrix->m[2][0] = (float)(2.0f * x * z - 2.0f * y * w);
    pMatrix->m[2][1] = (float)(2.0f * y * z + 2.0f * x * w);
    pMatrix->m[2][2] = (float)(1.0f - 2.0f * x * x - 2.0f * y * y);
    pMatrix->m[2][3] = (float)(0.0f);
}

inline vr::HmdQuaternion_t EulerAngleToQuaternion(const double* yaw_pitch_roll) {
    vr::HmdQuaternion_t q;
    // Abbreviations for the various angular functions
    double cy = cos(yaw_pitch_roll[0] * 0.5);
    double sy = sin(yaw_pitch_roll[0] * 0.5);
    double cr = cos(yaw_pitch_roll[2] * 0.5);
    double sr = sin(yaw_pitch_roll[2] * 0.5);
    double cp = cos(yaw_pitch_roll[1] * 0.5);
    double sp = sin(yaw_pitch_roll[1] * 0.5);

    q.w = cy * cr * cp + sy * sr * sp;
    q.x = cy * sr * cp - sy * cr * sp;
    q.y = cy * cr * sp + sy * sr * cp;
    q.z = sy * cr * cp - cy * sr * sp;
    return q;
}

inline vr::HmdVector4_t Lerp(vr::HmdVector4_t& v1, vr::HmdVector4_t& v2, double lambda) {
    vr::HmdVector4_t res;
    res.v[0] = (float)((1 - lambda) * v1.v[0] + lambda * v2.v[0]);
    res.v[1] = (float)((1 - lambda) * v1.v[1] + lambda * v2.v[1]);
    res.v[2] = (float)((1 - lambda) * v1.v[2] + lambda * v2.v[2]);
    res.v[3] = 1;

    return res;
}

inline vr::HmdQuaternionf_t
Slerp(vr::HmdQuaternionf_t& q1, vr::HmdQuaternionf_t& q2, double lambda) {
    if (lambda <= 0.0) {
        return q1;
    }
    if (lambda >= 1.0) {
        return q2;
    }
    if (q1.w != q2.w || q1.x != q2.x || q1.y != q2.y || q1.z != q2.z) {
        float dotproduct = q1.x * q2.x + q1.y * q2.y + q1.z * q2.z + q1.w * q2.w;
        dotproduct = (std::max)(-1.0f, (std::min)(1.0f, dotproduct));

        float coeff1, coeff2;
        const float theta = std::acos(dotproduct);
        const float st = std::sin(theta);
        if (st > 1e-5f) {
            const float invSt = 1.0f / st;
            coeff1 = std::sin(static_cast<float>(1.0 - lambda) * theta) * invSt;
            coeff2 = std::sin(static_cast<float>(lambda) * theta) * invSt;
        } else {
            coeff1 = static_cast<float>(1.0 - lambda);
            coeff2 = static_cast<float>(lambda);
        }

        vr::HmdQuaternionf_t res;
        res.w = coeff1 * q1.w + coeff2 * q2.w;
        res.x = coeff1 * q1.x + coeff2 * q2.x;
        res.y = coeff1 * q1.y + coeff2 * q2.y;
        res.z = coeff1 * q1.z + coeff2 * q2.z;

        const float normSq = res.w * res.w + res.x * res.x + res.y * res.y + res.z * res.z;
        if (normSq > 0.0f) {
            const float invNorm = 1.0f / std::sqrt(normSq);
            res.w *= invNorm;
            res.x *= invNorm;
            res.y *= invNorm;
            res.z *= invNorm;
        }

        return res;
    } else {
        return q1;
    }
}

// Sourced from https://mariogc.com/post/angular-velocity-quaternions/
inline vr::HmdVector3d_t AngularVelocityBetweenQuats(
    const vr::HmdQuaternion_t& q1, const vr::HmdQuaternion_t& q2, double dt
) {
    double r = (2.0f / dt);
    return { (q1.w * q2.x - q1.x * q2.w - q1.y * q2.z + q1.z * q2.y) * r,
             (q1.w * q2.y + q1.x * q2.z - q1.y * q2.w - q1.z * q2.x) * r,
             (q1.w * q2.z - q1.x * q2.y + q1.y * q2.x - q1.z * q2.w) * r };
}

#ifdef _WIN32
typedef void(WINAPI* RtlGetVersion_FUNC)(OSVERSIONINFOEXW*);

inline std::wstring GetWindowsOSVersion() {
    HMODULE hModule;
    OSVERSIONINFOEXW ver;

    hModule = LoadLibraryW(L"ntdll.dll");
    if (hModule == NULL) {
        return L"Unknown";
    }
    RtlGetVersion_FUNC RtlGetVersion = (RtlGetVersion_FUNC)GetProcAddress(hModule, "RtlGetVersion");
    if (RtlGetVersion == NULL) {
        FreeLibrary(hModule);
        return L"Unknown";
    }
    memset(&ver, 0, sizeof(ver));
    ver.dwOSVersionInfoSize = sizeof(ver);
    RtlGetVersion(&ver);

    FreeLibrary(hModule);

    wchar_t buf[1000];
    _snwprintf_s(
        buf,
        sizeof(buf) / sizeof(buf[0]),
        L"MajorVersion=%d MinorVersion=%d Build=%d",
        ver.dwMajorVersion,
        ver.dwMinorVersion,
        ver.dwBuildNumber
    );
    return buf;
}
#endif
