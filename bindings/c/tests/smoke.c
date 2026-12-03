/* Smoke test for gc_iso.h (C99 with -Dbool=int + C++17). */
#define _CRT_SECURE_NO_WARNINGS
#include "gc_iso.h"

#include <assert.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int g_cb_hits = 0;
static int32_t g_last_result = 0;
static int g_post_hits = 0;
static int g_touch_hits = 0;

static void on_touch(void* addr, size_t len) {
    (void)addr;
    if (len > 0) {
        g_touch_hits += 1;
    }
}

static void on_async_post(void) {
    g_post_hits += 1;
}

static void on_file_cb(int32_t result, DVDFileInfo* fi) {
    (void)fi;
    g_last_result = result;
    g_cb_hits += 1;
}

static void on_cmd_cb(int32_t result, DVDCommandBlock* block) {
    (void)block;
    g_last_result = result;
    g_cb_hits += 1;
}

static void write_u32_be(uint8_t* dst, uint32_t v) {
    dst[0] = (uint8_t)((v >> 24) & 0xFFu);
    dst[1] = (uint8_t)((v >> 16) & 0xFFu);
    dst[2] = (uint8_t)((v >> 8) & 0xFFu);
    dst[3] = (uint8_t)(v & 0xFFu);
}

static void write_synthetic_gcm(const char* path) {
    static uint8_t img[0x8000];
    const char* title = "Super Smash Bros. Melee";
    const char* names = "PlFxNr.dat\0audio\0bgm.hps";
    const char* pl_data = "fox-vanilla-bytes";
    const char* bgm_data = "battlefield-hps";
    const size_t pl_len = strlen(pl_data);
    const size_t bgm_len = strlen(bgm_data);
    const uint32_t dol_off = 0x2500u;
    const uint32_t fst_off = 0x2800u;
    const uint32_t file1_off = 0x3000u;
    const uint32_t file2_off = 0x3040u;
    const size_t names_len = 25u; /* includes trailing NUL */
    const uint32_t fst_size = (uint32_t)(4u * 12u + names_len);
    size_t i;
    FILE* f;

    memset(img, 0, sizeof img);
    memcpy(img, "GALE01", 6);
    img[6] = 0;
    img[7] = 2;
    img[8] = 1;
    write_u32_be(img + 0x1C, 0xC2339F3Du);
    memcpy(img + 0x20, title, strlen(title));

    /* Minimal apploader + valid DOL (0x120 bytes) */
    memcpy(img + 0x2440, "2001/10/04", 10);
    write_u32_be(img + dol_off, 0x100u);
    write_u32_be(img + dol_off + 0x90, 0x20u);
    for (i = 0; i < 0x20u; ++i) {
        img[dol_off + 0x100u + i] = (uint8_t)(0xA0u + i);
    }

    /* BB2 offsets */
    write_u32_be(img + 0x0420, dol_off);
    write_u32_be(img + 0x0424, fst_off);
    write_u32_be(img + 0x0428, fst_size);
    write_u32_be(img + 0x042C, fst_size);

    /* FST entries: root(0), PlFxNr.dat(1), audio(2), bgm.hps(3) */
    img[fst_off + 0] = 1;
    write_u32_be(img + fst_off + 8, 4u);

    img[fst_off + 12] = 0;
    write_u32_be(img + fst_off + 12 + 4, file1_off);
    write_u32_be(img + fst_off + 12 + 8, (uint32_t)pl_len);

    write_u32_be(img + fst_off + 24, 11u);
    img[fst_off + 24] = 1;
    write_u32_be(img + fst_off + 24 + 8, 4u);

    write_u32_be(img + fst_off + 36, 17u);
    img[fst_off + 36] = 0;
    write_u32_be(img + fst_off + 36 + 4, file2_off);
    write_u32_be(img + fst_off + 36 + 8, (uint32_t)bgm_len);

    memcpy(img + fst_off + 48, names, names_len);
    memcpy(img + file1_off, pl_data, pl_len);
    memcpy(img + file2_off, bgm_data, bgm_len);

    f = fopen(path, "wb");
    assert(f != NULL);
    assert(fwrite(img, 1, sizeof img, f) == sizeof img);
    assert(fclose(f) == 0);
}

int main(void) {
    const char* tmp = getenv("TMPDIR");
    char iso_path[512];
    char ov_path[512];
    const char* ov_payload = "overlaid-c-smoke-payload-27";
    FILE* ov_file;
    DVDDiskID* disk_id;
    DVDDiskID gen_id;
    DVDDiskID read_id;
    DVDDriveInfo drive_info;
    int32_t dol_size = 0;
    const uint8_t* dol_ptr;
    GcDvdFile* listed = NULL;
    size_t listed_count = 0;
    uint8_t* sync_buf;
    size_t sync_len = 0;
    DVDFileInfo fi;
    uint8_t read_buf[64];
    DVDDir dir;
    DVDDirEntry dirent;
    const char* saved_name;
    GcOverlayFile ov;
    DVDCommandBlock cb1;
    DVDCommandBlock cb2;
    DVDCommandBlock cb3;
    char path_buf[64];

    /* Verify C ABI struct layouts match Rust compile-time assertions */
    assert(sizeof(DVDDiskID) == 32u);
    assert(sizeof(DVDDir) == 12u);
    assert(sizeof(DVDDriveInfo) == 32u);
    assert(offsetof(DVDFileInfo, cb) == 0u);
    assert(offsetof(DVDCommandBlock, state) == 2u * sizeof(void*) + 4u);
    assert(offsetof(DVDDirEntry, name) == 8u);

#ifdef _WIN32
    if (tmp == NULL) {
        tmp = getenv("TEMP");
    }
#endif
    if (tmp == NULL) {
        tmp = "/tmp";
    }
    snprintf(iso_path, sizeof iso_path, "%s/gc-iso-c-smoke.iso", tmp);
    snprintf(ov_path, sizeof ov_path, "%s/gc-iso-c-smoke-ov.dat", tmp);

    write_synthetic_gcm(iso_path);
    ov_file = fopen(ov_path, "wb");
    assert(ov_file != NULL);
    assert(fwrite(ov_payload, 1, strlen(ov_payload), ov_file) == strlen(ov_payload));
    assert(fclose(ov_file) == 0);

    DVDInit();
    assert(DVDGetDriveStatus() == DVD_STATE_NO_DISK);
    gc_dvd_set_hooks(on_touch, on_async_post);
    assert(gc_dvd_open(iso_path) == 1);
    assert(DVDGetDriveStatus() == DVD_STATE_END);
    assert(DVDCheckDisk() == 1);

    /* DiskID & DOL */
    disk_id = DVDGetCurrentDiskID();
    assert(disk_id != NULL);
    assert(memcmp(disk_id->gameName, "GALE", 4) == 0);
    assert(memcmp(disk_id->company, "01", 2) == 0);
    assert(disk_id->gameVersion == 2);
    assert(DVDGenerateDiskID(&gen_id, "GALE", "01", 0, 2) == &gen_id);
    assert(DVDCompareDiskID(disk_id, &gen_id) == 1);

    dol_ptr = DVDGetDOLLocation(&dol_size);
    assert(dol_ptr != NULL);
    assert(dol_size == 0x120);
    assert(dol_ptr[0x100] == 0xA0u);

    /* Sync file list & read */
    assert(gc_dvd_list_files(&listed, &listed_count) == 1);
    assert(listed_count == 2u);
    assert(strcmp(listed[0].path, "/PlFxNr.dat") == 0);
    assert(strcmp(listed[1].path, "/audio/bgm.hps") == 0);
    gc_dvd_free_file_list(listed, listed_count);

    sync_buf = gc_dvd_read_file("/AUDIO/BGM.HPS", &sync_len);
    assert(sync_buf != NULL);
    assert(sync_len == strlen("battlefield-hps"));
    assert(memcmp(sync_buf, "battlefield-hps", sync_len) == 0);
    gc_dvd_free(sync_buf);

    /* EntryNum conversion, DVDOpen, sync & async read */
    assert(DVDConvertPathToEntrynum("/plfxnr.dat") == 1);
    assert(DVDConvertEntrynumToPath(3, path_buf, (uint32_t)sizeof path_buf) == 1);
    assert(strcmp(path_buf, "/audio/bgm.hps") == 0);

    memset(&fi, 0, sizeof fi);
    assert(DVDOpen("/PlFxNr.dat", &fi) == 1);
    assert(fi.length == (uint32_t)strlen("fox-vanilla-bytes"));
    memset(read_buf, 0, sizeof read_buf);
    assert(DVDReadPrio(&fi, read_buf, (int32_t)fi.length, 0, 2) == (int32_t)fi.length);
    assert(memcmp(read_buf, "fox-vanilla-bytes", fi.length) == 0);
    assert(g_touch_hits >= 1);

    memset(read_buf, 0, sizeof read_buf);
    assert(DVDReadAsync(&fi, read_buf, (int32_t)fi.length, 0, on_file_cb) == 1);
    gc_dvd_wait_idle();
    assert(g_cb_hits == 0);
    assert(gc_dvd_deliver() == 1);
    assert(g_cb_hits == 1);
    assert(g_last_result == (int32_t)fi.length);
    assert(memcmp(read_buf, "fox-vanilla-bytes", fi.length) == 0);
    assert(DVDSeekPrio(&fi, 4, 2) == DVD_RESULT_GOOD);
    assert(DVDClose(&fi) == 1);

    /* Directory iteration + overlay rebuild safety for dirent.name */
    assert(DVDOpenDir("/", &dir) == 1);
    assert(DVDReadDir(&dir, &dirent) == 1);
    saved_name = dirent.name;
    assert(saved_name != NULL);
    assert(strcmp(saved_name, "PlFxNr.dat") == 0);

    ov.disc_path = "/PlFxNr.dat";
    ov.host_path = ov_path;
    ov.size = strlen(ov_payload);
    gc_dvd_overlay_files(&ov, 1u);

    /* Previously returned dirent.name must still point to valid "PlFxNr.dat". */
    assert(strcmp(saved_name, "PlFxNr.dat") == 0);
    DVDRewindDir(&dir);
    assert(DVDCloseDir(&dir) == 1);

    sync_buf = gc_dvd_read_file("/PlFxNr.dat", &sync_len);
    assert(sync_buf != NULL);
    assert(sync_len == strlen(ov_payload));
    assert(memcmp(sync_buf, ov_payload, sync_len) == 0);
    gc_dvd_free(sync_buf);

    /* Deferred async callbacks (must not fire inline) */
    memset(&cb1, 0, sizeof cb1);
    memset(&cb2, 0, sizeof cb2);
    memset(&cb3, 0, sizeof cb3);
    assert(DVDReadDiskID(&cb1, &read_id, on_cmd_cb) == 1);
    assert(DVDInquiryAsync(&cb2, &drive_info, on_cmd_cb) == 1);
    assert(DVDCancelAsync(&cb3, on_cmd_cb) == 1);
    assert(g_cb_hits == 1);
    assert(gc_dvd_deliver() == 3);
    assert(g_cb_hits == 4);

    assert(DVDCancelAllAsync(on_cmd_cb) == 1);
    assert(g_cb_hits == 4);
    assert(gc_dvd_deliver() == 1);
    assert(g_cb_hits == 5);
    assert(g_last_result == DVD_RESULT_CANCELED);
    assert(g_post_hits >= 5);

    gc_dvd_close();
    remove(iso_path);
    remove(ov_path);

    printf("gc_iso C99/C++17 smoke OK\n");
    return 0;
}
