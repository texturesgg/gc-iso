/*
 * gc_iso.h - C99 / C++17 ABI for gc-iso: GameCube/Wii disc DVD runtime,
 * case-insensitive FST with file overlays, and Dolphin SDK DVD* async ABI.
 *
 * All boolean parameters and return values use explicit `int` (0 = false,
 * non-zero = true) rather than `<stdbool.h>` `bool`, so hosts compiled with
 * `-Dbool=int` (such as Melee decomp ports) never hit ABI mismatches.
 *
 * SPDX-License-Identifier: MIT
 */

#ifndef GC_ISO_H
#define GC_ISO_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define GC_ISO_VERSION_MAJOR 0
#define GC_ISO_VERSION_MINOR 3
#define GC_ISO_VERSION_PATCH 0

#ifndef GC_ISO_API
#if defined(_WIN32) && !defined(GC_ISO_STATIC)
#if defined(GC_ISO_EXPORTS)
#define GC_ISO_API __declspec(dllexport)
#else
#define GC_ISO_API __declspec(dllimport)
#endif
#else
#define GC_ISO_API
#endif
#endif

/* -------------------------------------------------------------------------
 * Host lifecycle, overlay, and thread-safe synchronous disc I/O (gc_dvd_*)
 * ------------------------------------------------------------------------- */

typedef struct GcOverlayFile {
    const char* disc_path; /* Disc path (e.g. "/PlFxNr.dat"), case-insensitive */
    const char* host_path; /* Path on host filesystem */
    size_t size;           /* Exposed file size in bytes (<= UINT32_MAX) */
} GcOverlayFile;

typedef struct GcDvdFile {
    char* path; /* Canonical "/dir/name", malloc'd; free via gc_dvd_free_file_list or free() */
} GcDvdFile;

typedef void (*GcDvdTouchFn)(void* addr, size_t len);
typedef void (*GcDvdAsyncPostFn)(void);

/* Register optional write-tracking and async-completion notification hooks. */
GC_ISO_API void gc_dvd_set_hooks(GcDvdTouchFn touch, GcDvdAsyncPostFn async_post);

/* Open a GameCube/Wii disc image (.iso/.gcm, plus .ciso/.gcz/.rvz/.wia/.wbfs
 * when built with the `compressed` feature). Returns 1 on success, 0 on error. */
GC_ISO_API int gc_dvd_open(const char* disc_path);

/* Stop the async DVD worker and close the active disc image. */
GC_ISO_API void gc_dvd_close(void);

/* Replace the active overlay file table and rebuild the merged FST. */
GC_ISO_API void gc_dvd_overlay_files(const GcOverlayFile* files, size_t count);

/* List every file in the active merged FST. Returns 1 on success, 0 on error.
 * Free the returned array and strings with `gc_dvd_free_file_list` (or `free`). */
GC_ISO_API int gc_dvd_list_files(GcDvdFile** files, size_t* count);

/* Read a disc or overlay file synchronously into a newly allocated buffer
 * (thread-safe). Writes byte length to `*size`. Free with `gc_dvd_free` (or `free`). */
GC_ISO_API uint8_t* gc_dvd_read_file(const char* path, size_t* size);

/* Free a buffer returned by `gc_dvd_read_file`. Safe to call with NULL. */
GC_ISO_API void gc_dvd_free(void* ptr);

/* Free a file list returned by `gc_dvd_list_files`. Safe to call with NULL. */
GC_ISO_API void gc_dvd_free_file_list(GcDvdFile* files, size_t count);

/* Deliver completed async DVD callbacks on the caller's thread. Returns count. */
GC_ISO_API int gc_dvd_deliver(void);

/* Block until the DVD worker thread has finished all queued commands. */
GC_ISO_API void gc_dvd_wait_idle(void);

/* -------------------------------------------------------------------------
 * Dolphin SDK DVD* C99 ABI (skipped if <dolphin/dvd.h> was included first)
 * ------------------------------------------------------------------------- */

#ifndef _DOLPHIN_DVD_H_

#define DVD_RESULT_GOOD        0
#define DVD_RESULT_FATAL_ERROR (-1)
#define DVD_RESULT_IGNORED     (-2)
#define DVD_RESULT_CANCELED    (-6)

#define DVD_STATE_FATAL_ERROR   (-1)
#define DVD_STATE_END            0
#define DVD_STATE_BUSY           1
#define DVD_STATE_WAITING        2
#define DVD_STATE_COVER_CLOSED   3
#define DVD_STATE_NO_DISK        4
#define DVD_STATE_COVER_OPEN     5
#define DVD_STATE_WRONG_DISK     6
#define DVD_STATE_MOTOR_STOPPED  7
#define DVD_STATE_PAUSING        8
#define DVD_STATE_IGNORED        9
#define DVD_STATE_CANCELED       10
#define DVD_STATE_RETRY          11

#define DVD_MIN_TRANSFER_SIZE    32

#define DVD_COMMAND_NONE                  0
#define DVD_COMMAND_READ                  1
#define DVD_COMMAND_SEEK                  2
#define DVD_COMMAND_CHANGE_DISK           3
#define DVD_COMMAND_BSREAD                4
#define DVD_COMMAND_READID                5
#define DVD_COMMAND_INITSTREAM            6
#define DVD_COMMAND_CANCELSTREAM          7
#define DVD_COMMAND_STOP_STREAM_AT_END    8
#define DVD_COMMAND_REQUEST_AUDIO_ERROR   9
#define DVD_COMMAND_REQUEST_PLAY_ADDR     10
#define DVD_COMMAND_REQUEST_START_ADDR    11
#define DVD_COMMAND_REQUEST_LENGTH        12
#define DVD_COMMAND_AUDIO_BUFFER_CONFIG   13
#define DVD_COMMAND_INQUIRY               14
#define DVD_COMMAND_BS_CHANGE_DISK        15
#define DVD_COMMAND_UNK_16                16

typedef struct DVDDiskID {
    char gameName[4];
    char company[2];
    uint8_t diskNumber;
    uint8_t gameVersion;
    uint8_t streaming;
    uint8_t streamingBufSize;
    uint8_t padding[22];
} DVDDiskID;

typedef struct DVDCommandBlock DVDCommandBlock;
typedef void (*DVDCBCallback)(int32_t result, DVDCommandBlock* block);

struct DVDCommandBlock {
    DVDCommandBlock* next;
    DVDCommandBlock* prev;
    uint32_t command;
    int32_t state;
    uint32_t offset;
    uint32_t length;
    void* addr;
    uint32_t currTransferSize;
    uint32_t transferredSize;
    DVDDiskID* id;
    DVDCBCallback callback;
    void* userData;
};

typedef struct DVDFileInfo DVDFileInfo;
typedef void (*DVDCallback)(int32_t result, DVDFileInfo* fileInfo);

struct DVDFileInfo {
    DVDCommandBlock cb;
    uint32_t startAddr;
    uint32_t length;
    DVDCallback callback;
    void* auroraHandle; /* Opaque host handle (matches TARGET_PC in dolphin/dvd.h) */
};

typedef struct DVDDir {
    uint32_t entryNum;
    uint32_t location;
    uint32_t next;
} DVDDir;

typedef struct DVDDirEntry {
    uint32_t entryNum;
    int isDir;
    char* name;
} DVDDirEntry;

typedef struct DVDDriveInfo {
    uint16_t revisionLevel;
    uint16_t deviceCode;
    uint32_t releaseDate;
    uint8_t padding[24];
} DVDDriveInfo;

GC_ISO_API void DVDInit(void);
GC_ISO_API void DVDReset(void);
GC_ISO_API int DVDResetRequired(void);
GC_ISO_API void DVDPause(void);
GC_ISO_API void DVDResume(void);
GC_ISO_API int32_t DVDGetDriveStatus(void);
GC_ISO_API int DVDCheckDisk(void);
GC_ISO_API DVDDiskID* DVDGetCurrentDiskID(void);
GC_ISO_API const uint8_t* DVDGetDOLLocation(int32_t* out_size);
GC_ISO_API int32_t DVDGetCommandBlockStatus(const DVDCommandBlock* block);
GC_ISO_API int32_t DVDGetFileInfoStatus(const DVDFileInfo* fileInfo);
GC_ISO_API int32_t DVDGetTransferredSize(DVDFileInfo* fileInfo);
GC_ISO_API int DVDSetAutoInvalidation(int autoInval);
GC_ISO_API int DVDSetAutoFatalMessaging(int enable);

GC_ISO_API int32_t DVDConvertPathToEntrynum(const char* pathPtr);
GC_ISO_API int DVDConvertEntrynumToPath(int32_t entrynum, char* path, uint32_t maxlen);
GC_ISO_API int DVDFastOpen(int32_t entrynum, DVDFileInfo* fileInfo);
GC_ISO_API int DVDOpen(const char* fileName, DVDFileInfo* fileInfo);
GC_ISO_API int DVDClose(DVDFileInfo* fileInfo);

GC_ISO_API int DVDReadAsyncPrio(
    DVDFileInfo* fileInfo,
    void* addr,
    int32_t length,
    int32_t offset,
    DVDCallback callback,
    int32_t prio
);
GC_ISO_API int32_t DVDReadPrio(
    DVDFileInfo* fileInfo,
    void* addr,
    int32_t length,
    int32_t offset,
    int32_t prio
);
GC_ISO_API int DVDSeekAsyncPrio(
    DVDFileInfo* fileInfo,
    int32_t offset,
    DVDCallback callback,
    int32_t prio
);
GC_ISO_API int32_t DVDSeekPrio(DVDFileInfo* fileInfo, int32_t offset, int32_t prio);

#define DVDReadAsync(fileInfo, addr, length, offset, callback) \
    DVDReadAsyncPrio((fileInfo), (addr), (length), (offset), (callback), 2)

GC_ISO_API int DVDGetCurrentDir(char* path, uint32_t maxlen);
GC_ISO_API int DVDChangeDir(const char* dirName);
GC_ISO_API int DVDFastOpenDir(int32_t entrynum, DVDDir* dir);
GC_ISO_API int DVDOpenDir(const char* dirName, DVDDir* dir);
GC_ISO_API int DVDReadDir(DVDDir* dir, DVDDirEntry* dirent);
GC_ISO_API int DVDCloseDir(DVDDir* dir);
GC_ISO_API void DVDRewindDir(DVDDir* dir);

GC_ISO_API int DVDCancelAsync(DVDCommandBlock* block, DVDCBCallback callback);
GC_ISO_API int32_t DVDCancel(volatile DVDCommandBlock* block);
GC_ISO_API int DVDCancelAllAsync(DVDCBCallback callback);
GC_ISO_API int32_t DVDCancelAll(void);

GC_ISO_API int DVDReadDiskID(DVDCommandBlock* block, DVDDiskID* diskID, DVDCBCallback callback);
GC_ISO_API int DVDInquiryAsync(DVDCommandBlock* block, DVDDriveInfo* info, DVDCBCallback callback);
GC_ISO_API int32_t DVDInquiry(DVDCommandBlock* block, DVDDriveInfo* info);
GC_ISO_API int DVDCompareDiskID(const DVDDiskID* id1, const DVDDiskID* id2);
GC_ISO_API DVDDiskID* DVDGenerateDiskID(
    DVDDiskID* id,
    const char* game,
    const char* company,
    uint8_t diskNum,
    uint8_t version
);

GC_ISO_API int DVDPrepareStreamAbsAsync(
    DVDCommandBlock* block,
    uint32_t length,
    uint32_t offset,
    DVDCBCallback callback
);
GC_ISO_API int DVDPrepareStreamAsync(
    DVDFileInfo* fileInfo,
    uint32_t length,
    uint32_t offset,
    DVDCallback callback
);
GC_ISO_API int32_t DVDPrepareStream(DVDFileInfo* fileInfo, uint32_t length, uint32_t offset);
GC_ISO_API int DVDCancelStreamAsync(DVDCommandBlock* block, DVDCBCallback callback);
GC_ISO_API int32_t DVDCancelStream(DVDCommandBlock* block);
GC_ISO_API int DVDStopStreamAtEndAsync(DVDCommandBlock* block, DVDCBCallback callback);
GC_ISO_API int32_t DVDStopStreamAtEnd(DVDCommandBlock* block);
GC_ISO_API int DVDGetStreamErrorStatusAsync(DVDCommandBlock* block, DVDCBCallback callback);
GC_ISO_API int32_t DVDGetStreamErrorStatus(DVDCommandBlock* block);
GC_ISO_API int DVDGetStreamPlayAddrAsync(DVDCommandBlock* block, DVDCBCallback callback);
GC_ISO_API int32_t DVDGetStreamPlayAddr(DVDCommandBlock* block);
GC_ISO_API int DVDGetStreamStartAddrAsync(DVDCommandBlock* block, DVDCBCallback callback);
GC_ISO_API int32_t DVDGetStreamStartAddr(DVDCommandBlock* block);
GC_ISO_API int DVDGetStreamLengthAsync(DVDCommandBlock* block, DVDCBCallback callback);
GC_ISO_API int32_t DVDGetStreamLength(DVDCommandBlock* block);
GC_ISO_API int DVDChangeDiskAsyncForBS(DVDCommandBlock* block, DVDCBCallback callback);
GC_ISO_API int DVDChangeDiskAsync(DVDCommandBlock* block, DVDDiskID* id, DVDCBCallback callback);
GC_ISO_API int32_t DVDChangeDisk(DVDCommandBlock* block, DVDDiskID* id);
GC_ISO_API int DVDStopMotorAsync(DVDCommandBlock* block, DVDCBCallback callback);
GC_ISO_API int32_t DVDStopMotor(DVDCommandBlock* block);

#endif /* _DOLPHIN_DVD_H_ */

#ifdef __cplusplus
}
#endif

#endif /* GC_ISO_H */
