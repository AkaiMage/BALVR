
#include "Logger.h"
#include "Utils.h"
#include "bindings.h"
#include <mutex>
#include <string.h>

static const char NAL_PREFIX_3B[] = { 0x00, 0x00, 0x01 };
static const char NAL_PREFIX_4B[] = { 0x00, 0x00, 0x00, 0x01 };

static const unsigned char H264_NAL_TYPE_SPS = 7;
static const unsigned char HEVC_NAL_TYPE_VPS = 32;

static const unsigned char H264_NAL_TYPE_AUD = 9;
static const unsigned char HEVC_NAL_TYPE_AUD = 35;

static int getNalPrefixSize(const unsigned char* buf, int len) {
    if (len >= 3 && memcmp(buf, NAL_PREFIX_3B, sizeof(NAL_PREFIX_3B)) == 0) {
        return sizeof(NAL_PREFIX_3B);
    } else if (len >= 4 && memcmp(buf, NAL_PREFIX_4B, sizeof(NAL_PREFIX_4B)) == 0) {
        return sizeof(NAL_PREFIX_4B);
    } else {
        return -1;
    }
}

/*
Sends the (VPS + )SPS + PPS video configuration headers from H.264 or H.265 stream as a sequence of
NALs. (VPS + )SPS + PPS have short size (8bytes + 28bytes in some environment), so we can assume
SPS + PPS is contained in first fragment.
*/
void sendHeaders(int codec, unsigned char*& buf, int& len, int nalNum) {
    unsigned char* cursor = buf;
    int headersLen = 0;
    int foundHeaders = -1; // Offset by 1 header to find the length until the next header

    while (len - headersLen >= 3) {
        const int prefixSize = getNalPrefixSize(cursor, len - headersLen);
        if (prefixSize < 0 || prefixSize == len - headersLen) {
            cursor++;
            headersLen++;
            continue;
        }
        foundHeaders++;
        if (foundHeaders == nalNum) {
            break;
        }
        headersLen += prefixSize;
        cursor += prefixSize;
    }

    if (foundHeaders != nalNum) {
        return;
    }

    SetVideoConfigNals((const unsigned char*)buf, headersLen, codec);

    // move the cursor forward excluding config NALs
    buf = cursor;
    len -= headersLen;
}

void processH264Nals(unsigned char*& buf, int& len) {
    int prefixSize = getNalPrefixSize(buf, len);
    if (prefixSize < 0 || prefixSize >= len) {
        return;
    }
    unsigned char nalType = buf[prefixSize] & 0x1F;

    if (nalType == H264_NAL_TYPE_AUD && len > prefixSize * 2 + 2) {
        buf += prefixSize + 2;
        len -= prefixSize + 2;
        prefixSize = getNalPrefixSize(buf, len);
        if (prefixSize < 0 || prefixSize >= len) {
            return;
        }
        nalType = buf[prefixSize] & 0x1F;
    }
    if (nalType == H264_NAL_TYPE_SPS) {
        sendHeaders(BALVR_CODEC_H264, buf, len, 2); // 2 headers SPS and PPS
    }
}

void processHevcNals(unsigned char*& buf, int& len) {
    int prefixSize = getNalPrefixSize(buf, len);
    if (prefixSize < 0 || prefixSize >= len) {
        return;
    }
    unsigned char nalType = (buf[prefixSize] >> 1) & 0x3F;

    if (nalType == HEVC_NAL_TYPE_AUD && len > prefixSize * 2 + 3) {
        buf += prefixSize + 3;
        len -= prefixSize + 3;
        prefixSize = getNalPrefixSize(buf, len);
        if (prefixSize < 0 || prefixSize >= len) {
            return;
        }
        nalType = (buf[prefixSize] >> 1) & 0x3F;
    }
    if (nalType == HEVC_NAL_TYPE_VPS) {
        sendHeaders(BALVR_CODEC_HEVC, buf, len, 3); // 3 headers VPS, SPS and PPS
    }
}

void ParseFrameNals(
    int codec,
    unsigned char* buf,
    int len,
    unsigned long long targetTimestampNs,
    bool isIdr,
    bool isFrameComplete,
    int eyeIndex
) {
    if (!buf || len < 4) {
        return;
    }

    if (codec == BALVR_CODEC_H264) {
        processH264Nals(buf, len);
    } else if (codec == BALVR_CODEC_HEVC) {
        processHevcNals(buf, len);
    } else if (codec == BALVR_CODEC_AV1 && isIdr) {
        SetVideoConfigNals(0, 0, codec);
    }

    if (len <= 0) {
        return;
    }

    VideoSend(targetTimestampNs, buf, len, isIdr, isFrameComplete, (unsigned char)eyeIndex);
}
