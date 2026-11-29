#ifndef MACOS_CAPTURE_H
#define MACOS_CAPTURE_H

#include <stdint.h>
#include <stdbool.h>

typedef void (*VdsEncodedCallback)(
    void* ctx,
    uint64_t seq,
    int64_t pts_us,
    bool is_keyframe,
    uint32_t width,
    uint32_t height,
    uint8_t nalu_len_size,
    const uint8_t* avcc_ptr, uint32_t avcc_len,
    const uint8_t* sps_ptr,  uint32_t sps_len,
    const uint8_t* pps_ptr,  uint32_t pps_len,
    float luma_mean,
    uint64_t frame_hash
);

typedef void (*VdsRawTapCallback)(
    void* ctx,
    uint64_t seq,
    int64_t pts_us,
    uint32_t width,
    uint32_t height,
    const uint8_t* rgba_ptr,
    uint32_t rgba_len,
    float luma_mean
);

typedef void (*VdsVisionCallback)(
    void* ctx,
    uint64_t seq,
    const uint8_t* json_ptr,
    uint32_t json_len
);

typedef void (*VdsHotplugCallback)(
    void* ctx,
    bool connected
);

// Device enumeration: returns JSON string (caller must free via vds_free_string)
char* vds_list_cameras_json(void);
void  vds_free_string(char* ptr);
int32_t vds_tcc_status(void);

// Lifecycle (binds by stable unique_id rather than array index)
bool vds_capture_start(
    const char* device_unique_id,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t bitrate_bps,
    uint32_t gop_frames,
    uint32_t raw_tap_stride,
    void* ctx,
    VdsEncodedCallback on_encoded,
    VdsRawTapCallback on_raw_tap,
    VdsVisionCallback on_vision,
    char* out_name_buf,
    int32_t out_name_cap
);
void vds_capture_stop(void);
void vds_capture_force_idr(void);
void vds_set_vision_enabled(bool enabled);
void vds_set_raw_tap_enabled(bool enabled);
void vds_set_hotplug_callback(void* ctx, VdsHotplugCallback cb);

#endif
