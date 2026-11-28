// SPDX-License-Identifier: AGPL-3.0-only
//
// Minimal stand-in for <curl/curl.h>. chiaki-ng's private lib/src/aia.h
// (included by common.c) needs only the CURL handle type; the AIA code that
// actually calls curl is not built (see build.rs and stubs.c).
#ifndef CHIAKI_SYS_CURL_SHIM_H
#define CHIAKI_SYS_CURL_SHIM_H

typedef void CURL;

#endif
