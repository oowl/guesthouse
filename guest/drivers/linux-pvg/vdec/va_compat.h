/* SPDX-License-Identifier: MIT */
/*
 * Stands in for the headers of libva 2.x (va/va.h and those beside it) where
 * kosm_drv_video.c is compiled and checked without them
 * (-DKOSM_VDEC_USE_STUB_VA): on macOS, and on Linux without libva's, as in CI.
 * The packages are built with the system's. The names, values and structures
 * are libva's, Copyright (c) 2007-2019 Intel Corporation, under the MIT
 * licence: the notice is in THIRD-PARTY.md at the top of this repo.
 */
#ifndef KOSM_VDEC_VA_COMPAT_H
#define KOSM_VDEC_VA_COMPAT_H

#include <stdint.h>

#define VA_MAJOR_VERSION 1
#define VA_MINOR_VERSION 22

typedef int VAStatus;
typedef unsigned int VAGenericID;
typedef VAGenericID VAConfigID;
typedef VAGenericID VAContextID;
typedef VAGenericID VASurfaceID;
typedef VAGenericID VABufferID;
typedef VAGenericID VAImageID;
typedef VAGenericID VASubpictureID;
typedef void *VADisplay;

#define VA_INVALID_ID              0xffffffffu
#define VA_INVALID_SURFACE         VA_INVALID_ID
#define VA_STATUS_SUCCESS          0x00000000
#define VA_STATUS_ERROR_OPERATION_FAILED        0x00000001
#define VA_STATUS_ERROR_ALLOCATION_FAILED       0x00000002
#define VA_STATUS_ERROR_INVALID_DISPLAY         0x00000003
#define VA_STATUS_ERROR_INVALID_CONFIG          0x00000004
#define VA_STATUS_ERROR_INVALID_CONTEXT         0x00000005
#define VA_STATUS_ERROR_INVALID_SURFACE         0x00000006
#define VA_STATUS_ERROR_INVALID_BUFFER          0x00000007
#define VA_STATUS_ERROR_INVALID_IMAGE           0x00000008
#define VA_STATUS_ERROR_INVALID_SUBPICTURE      0x00000009
#define VA_STATUS_ERROR_ATTR_NOT_SUPPORTED      0x0000000a
#define VA_STATUS_ERROR_MAX_NUM_EXCEEDED        0x0000000b
#define VA_STATUS_ERROR_UNSUPPORTED_PROFILE     0x0000000c
#define VA_STATUS_ERROR_UNSUPPORTED_ENTRYPOINT  0x0000000d
#define VA_STATUS_ERROR_UNSUPPORTED_RT_FORMAT   0x0000000e
#define VA_STATUS_ERROR_UNSUPPORTED_BUFFERTYPE  0x0000000f
#define VA_STATUS_ERROR_SURFACE_BUSY            0x00000010
#define VA_STATUS_ERROR_HW_BUSY 0x00000022
#define VA_STATUS_ERROR_FLAG_NOT_SUPPORTED      0x00000011
#define VA_STATUS_ERROR_INVALID_PARAMETER       0x00000012
#define VA_STATUS_ERROR_RESOLUTION_NOT_SUPPORTED 0x00000013
#define VA_STATUS_ERROR_UNIMPLEMENTED           0x00000014
#define VA_STATUS_ERROR_SURFACE_IN_DISPLAYING   0x00000015
#define VA_STATUS_ERROR_INVALID_IMAGE_FORMAT    0x00000016
#define VA_STATUS_ERROR_DECODING_ERROR          0x00000017
#define VA_STATUS_ERROR_INVALID_VALUE           0x00000019
#define VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE 0x00000022

#define VA_FOURCC(ch0, ch1, ch2, ch3)                                          \
	((uint32_t)(uint8_t)(ch0) | ((uint32_t)(uint8_t)(ch1) << 8) |          \
	 ((uint32_t)(uint8_t)(ch2) << 16) | ((uint32_t)(uint8_t)(ch3) << 24))

#define VA_FOURCC_NV12 VA_FOURCC('N', 'V', '1', '2')
#define VA_FOURCC_P010 VA_FOURCC('P', '0', '1', '0')

#define DRM_FORMAT_NV12   VA_FOURCC('N', 'V', '1', '2')
#define DRM_FORMAT_P010   VA_FOURCC('P', '0', '1', '0')
#define DRM_FORMAT_R8     VA_FOURCC('R', '8', ' ', ' ')
#define DRM_FORMAT_GR88   VA_FOURCC('G', 'R', '8', '8')
#define DRM_FORMAT_R16    VA_FOURCC('R', '1', '6', ' ')
#define DRM_FORMAT_GR1616 VA_FOURCC('G', 'R', '3', '2')
#define DRM_FORMAT_MOD_LINEAR 0ULL

#define VA_RT_FORMAT_YUV420    0x00000001u
#define VA_RT_FORMAT_YUV420_10 0x00000100u

#define VA_DEC_SLICE_MODE_NORMAL 0x00000001u
#define VA_ATTRIB_NOT_SUPPORTED  0x80000000u

#define VA_LSB_FIRST 1
#define VA_MSB_FIRST 2

#define VA_SURFACE_ATTRIB_NOT_SUPPORTED     0x00000000u
#define VA_SURFACE_ATTRIB_GETTABLE          0x00000001u
#define VA_SURFACE_ATTRIB_SETTABLE          0x00000002u
#define VA_SURFACE_ATTRIB_MEM_TYPE_VA       0x00000001u
#define VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME 0x20000000u
#define VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 0x40000000u

#define VA_EXPORT_SURFACE_READ_ONLY         0x0001u
#define VA_EXPORT_SURFACE_SEPARATE_LAYERS   0x0004u
#define VA_EXPORT_SURFACE_COMPOSED_LAYERS   0x0008u

typedef enum {
	VAProfileNone = -1,
	VAProfileH264Main = 6,
	VAProfileH264High = 7,
	VAProfileH264ConstrainedBaseline = 13,
	VAProfileHEVCMain = 17,
	VAProfileHEVCMain10 = 18,
	VAProfileVP9Profile0 = 19,
	VAProfileVP9Profile2 = 21,
	VAProfileAV1Profile0 = 32,
} VAProfile;

typedef enum {
	VAEntrypointVLD = 1,
} VAEntrypoint;

typedef enum {
	VAConfigAttribRTFormat = 0,
	VAConfigAttribDecSliceMode = 8,
	VAConfigAttribMaxPictureWidth = 34,
	VAConfigAttribMaxPictureHeight = 35,
} VAConfigAttribType;

typedef struct _VAConfigAttrib {
	VAConfigAttribType type;
	uint32_t value;
} VAConfigAttrib;

typedef enum {
	VAPictureParameterBufferType = 0,
	VAIQMatrixBufferType = 1,
	VABitPlaneBufferType = 2,
	VASliceGroupMapBufferType = 3,
	VASliceParameterBufferType = 4,
	VASliceDataBufferType = 5,
	VAImageBufferType = 10,
} VABufferType;

typedef enum {
	VASurfaceRendering = 1,
	VASurfaceDisplaying = 2,
	VASurfaceReady = 4,
	VASurfaceSkipped = 8,
} VASurfaceStatus;

typedef enum {
	VASurfaceAttribNone = 0,
	VASurfaceAttribPixelFormat = 1,
	VASurfaceAttribMinWidth = 2,
	VASurfaceAttribMaxWidth = 3,
	VASurfaceAttribMinHeight = 4,
	VASurfaceAttribMaxHeight = 5,
	VASurfaceAttribMemoryType = 6,
	VASurfaceAttribExternalBufferDescriptor = 7,
	VASurfaceAttribUsageHint = 8,
} VASurfaceAttribType;

typedef enum {
	VAGenericValueTypeInteger = 1,
	VAGenericValueTypeFloat = 2,
	VAGenericValueTypePointer = 3,
	VAGenericValueTypeFunc = 4,
} VAGenericValueType;

typedef struct _VAGenericValue {
	VAGenericValueType type;
	union {
		int32_t i;
		float f;
		void *p;
		void (*fn)(void);
	} value;
} VAGenericValue;

typedef struct _VASurfaceAttrib {
	VASurfaceAttribType type;
	uint32_t flags;
	VAGenericValue value;
} VASurfaceAttrib;

typedef struct _VASurfaceAttribExternalBuffers {
	uint32_t pixel_format;
	uint32_t width;
	uint32_t height;
	uint32_t data_size;
	uint32_t num_planes;
	uint32_t pitches[4];
	uint32_t offsets[4];
	uintptr_t *buffers;
	uint32_t num_buffers;
	uint32_t flags;
	void *private_data;
} VASurfaceAttribExternalBuffers;

typedef struct _VAImageFormat {
	uint32_t fourcc;
	uint32_t byte_order;
	uint32_t bits_per_pixel;
	uint32_t depth;
	uint32_t red_mask;
	uint32_t green_mask;
	uint32_t blue_mask;
	uint32_t alpha_mask;
	uint32_t va_reserved[4];
} VAImageFormat;

typedef struct _VAImage {
	VAImageID image_id;
	VAImageFormat format;
	VABufferID buf;
	uint16_t width;
	uint16_t height;
	uint32_t data_size;
	uint32_t num_planes;
	uint32_t pitches[3];
	uint32_t offsets[3];
	int32_t num_palette_entries;
	int32_t entry_bytes;
	int8_t component_order[4];
	uint32_t va_reserved[4];
} VAImage;

typedef struct _VARectangle {
	int16_t x;
	int16_t y;
	uint16_t width;
	uint16_t height;
} VARectangle;

typedef int VADisplayAttribType;
typedef struct _VADisplayAttribute {
	VADisplayAttribType type;
	int32_t min_value;
	int32_t max_value;
	int32_t value;
	uint32_t flags;
} VADisplayAttribute;

typedef struct _VABufferInfo {
	uintptr_t handle;
	uint32_t type;
	uint32_t mem_type;
	size_t mem_size;
	uint32_t va_reserved[4];
} VABufferInfo;

typedef struct _VADRMPRIMESurfaceDescriptor {
	uint32_t fourcc;
	uint32_t width;
	uint32_t height;
	uint32_t num_objects;
	struct {
		int fd;
		uint32_t size;
		uint64_t drm_format_modifier;
	} objects[4];
	uint32_t num_layers;
	struct {
		uint32_t drm_format;
		uint32_t num_planes;
		uint32_t object_index[4];
		uint32_t offset[4];
		uint32_t pitch[4];
	} layers[4];
} VADRMPRIMESurfaceDescriptor;

typedef struct _VAPictureH264 {
	VASurfaceID picture_id;
	uint32_t frame_idx;
	uint32_t flags;
	int32_t TopFieldOrderCnt;
	int32_t BottomFieldOrderCnt;
	uint32_t va_reserved[4];
} VAPictureH264;

typedef struct _VAPictureParameterBufferH264 {
	VAPictureH264 CurrPic;
	VAPictureH264 ReferenceFrames[16];
	uint16_t picture_width_in_mbs_minus1;
	uint16_t picture_height_in_mbs_minus1;
	uint8_t bit_depth_luma_minus8;
	uint8_t bit_depth_chroma_minus8;
	uint8_t num_ref_frames;
	union {
		struct {
			uint32_t chroma_format_idc : 2;
			uint32_t residual_colour_transform_flag : 1;
			uint32_t gaps_in_frame_num_value_allowed_flag : 1;
			uint32_t frame_mbs_only_flag : 1;
			uint32_t mb_adaptive_frame_field_flag : 1;
			uint32_t direct_8x8_inference_flag : 1;
			uint32_t MinLumaBiPredSize8x8 : 1;
			uint32_t log2_max_frame_num_minus4 : 4;
			uint32_t pic_order_cnt_type : 2;
			uint32_t log2_max_pic_order_cnt_lsb_minus4 : 4;
			uint32_t delta_pic_order_always_zero_flag : 1;
		} bits;
		uint32_t value;
	} seq_fields;
	uint8_t num_slice_groups_minus1;
	uint8_t slice_group_map_type;
	uint16_t slice_group_change_rate_minus1;
	int8_t pic_init_qp_minus26;
	int8_t pic_init_qs_minus26;
	int8_t chroma_qp_index_offset;
	int8_t second_chroma_qp_index_offset;
	union {
		struct {
			uint32_t entropy_coding_mode_flag : 1;
			uint32_t weighted_pred_flag : 1;
			uint32_t weighted_bipred_idc : 2;
			uint32_t transform_8x8_mode_flag : 1;
			uint32_t field_pic_flag : 1;
			uint32_t constrained_intra_pred_flag : 1;
			uint32_t pic_order_present_flag : 1;
			uint32_t deblocking_filter_control_present_flag : 1;
			uint32_t redundant_pic_cnt_present_flag : 1;
			uint32_t reference_pic_flag : 1;
		} bits;
		uint32_t value;
	} pic_fields;
	uint16_t frame_num;
	uint32_t va_reserved[4];
} VAPictureParameterBufferH264;

typedef struct _VAIQMatrixBufferH264 {
	uint8_t ScalingList4x4[6][16];
	uint8_t ScalingList8x8[2][64];
	uint32_t va_reserved[4];
} VAIQMatrixBufferH264;

typedef struct _VASliceParameterBufferH264 {
	uint32_t slice_data_size;
	uint32_t slice_data_offset;
	uint32_t slice_data_flag;
	uint16_t slice_data_bit_offset;
	uint16_t first_mb_in_slice;
	uint8_t slice_type;
	uint8_t direct_spatial_mv_pred_flag;
	uint8_t num_ref_idx_l0_active_minus1;
	uint8_t num_ref_idx_l1_active_minus1;
	uint8_t cabac_init_idc;
	int8_t slice_qp_delta;
	uint8_t disable_deblocking_filter_idc;
	int8_t slice_alpha_c0_offset_div2;
	int8_t slice_beta_offset_div2;
	VAPictureH264 RefPicList0[32];
	VAPictureH264 RefPicList1[32];
	uint8_t luma_log2_weight_denom;
	uint8_t chroma_log2_weight_denom;
	uint8_t luma_weight_l0_flag;
	int16_t luma_weight_l0[32];
	int16_t luma_offset_l0[32];
	uint8_t chroma_weight_l0_flag;
	int16_t chroma_weight_l0[32][2];
	int16_t chroma_offset_l0[32][2];
	uint8_t luma_weight_l1_flag;
	int16_t luma_weight_l1[32];
	int16_t luma_offset_l1[32];
	uint8_t chroma_weight_l1_flag;
	int16_t chroma_weight_l1[32][2];
	int16_t chroma_offset_l1[32][2];
	uint32_t va_reserved[4];
} VASliceParameterBufferH264;

#define VA_PICTURE_HEVC_INVALID			0x00000001
#define VA_PICTURE_HEVC_LONG_TERM_REFERENCE	0x00000008
#define VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE	0x00000010
#define VA_PICTURE_HEVC_RPS_ST_CURR_AFTER	0x00000020
#define VA_PICTURE_HEVC_RPS_LT_CURR		0x00000040

typedef struct _VAIQMatrixBufferHEVC {
	uint8_t ScalingList4x4[6][16];
	uint8_t ScalingList8x8[6][64];
	uint8_t ScalingList16x16[6][64];
	uint8_t ScalingList32x32[2][64];
	uint8_t ScalingListDC16x16[6];
	uint8_t ScalingListDC32x32[2];
	uint32_t va_reserved[4];
} VAIQMatrixBufferHEVC;

typedef struct _VAPictureHEVC {
	VASurfaceID picture_id;
	int32_t pic_order_cnt;
	uint32_t flags;
	uint32_t va_reserved[4];
} VAPictureHEVC;

typedef struct _VAPictureParameterBufferHEVC {
	VAPictureHEVC CurrPic;
	VAPictureHEVC ReferenceFrames[15];
	uint16_t pic_width_in_luma_samples;
	uint16_t pic_height_in_luma_samples;
	union {
		struct {
			uint32_t chroma_format_idc : 2;
			uint32_t separate_colour_plane_flag : 1;
			uint32_t pcm_enabled_flag : 1;
			uint32_t scaling_list_enabled_flag : 1;
			uint32_t transform_skip_enabled_flag : 1;
			uint32_t amp_enabled_flag : 1;
			uint32_t strong_intra_smoothing_enabled_flag : 1;
			uint32_t sign_data_hiding_enabled_flag : 1;
			uint32_t constrained_intra_pred_flag : 1;
			uint32_t cu_qp_delta_enabled_flag : 1;
			uint32_t weighted_pred_flag : 1;
			uint32_t weighted_bipred_flag : 1;
			uint32_t transquant_bypass_enabled_flag : 1;
			uint32_t tiles_enabled_flag : 1;
			uint32_t entropy_coding_sync_enabled_flag : 1;
			uint32_t pps_loop_filter_across_slices_enabled_flag : 1;
			uint32_t loop_filter_across_tiles_enabled_flag : 1;
			uint32_t pcm_loop_filter_disabled_flag : 1;
			uint32_t NoPicReorderingFlag : 1;
			uint32_t NoBiPredFlag : 1;
			uint32_t ReservedBits : 11;
		} bits;
		uint32_t value;
	} pic_fields;
	uint8_t sps_max_dec_pic_buffering_minus1;
	uint8_t bit_depth_luma_minus8;
	uint8_t bit_depth_chroma_minus8;
	uint8_t pcm_sample_bit_depth_luma_minus1;
	uint8_t pcm_sample_bit_depth_chroma_minus1;
	uint8_t log2_min_luma_coding_block_size_minus3;
	uint8_t log2_diff_max_min_luma_coding_block_size;
	uint8_t log2_min_transform_block_size_minus2;
	uint8_t log2_diff_max_min_transform_block_size;
	uint8_t log2_min_pcm_luma_coding_block_size_minus3;
	uint8_t log2_diff_max_min_pcm_luma_coding_block_size;
	uint8_t max_transform_hierarchy_depth_intra;
	uint8_t max_transform_hierarchy_depth_inter;
	int8_t init_qp_minus26;
	uint8_t diff_cu_qp_delta_depth;
	int8_t pps_cb_qp_offset;
	int8_t pps_cr_qp_offset;
	uint8_t log2_parallel_merge_level_minus2;
	uint8_t num_tile_columns_minus1;
	uint8_t num_tile_rows_minus1;
	uint16_t column_width_minus1[19];
	uint16_t row_height_minus1[21];
	union {
		struct {
			uint32_t lists_modification_present_flag : 1;
			uint32_t long_term_ref_pics_present_flag : 1;
			uint32_t sps_temporal_mvp_enabled_flag : 1;
			uint32_t cabac_init_present_flag : 1;
			uint32_t output_flag_present_flag : 1;
			uint32_t dependent_slice_segments_enabled_flag : 1;
			uint32_t pps_slice_chroma_qp_offsets_present_flag : 1;
			uint32_t sample_adaptive_offset_enabled_flag : 1;
			uint32_t deblocking_filter_override_enabled_flag : 1;
			uint32_t pps_disable_deblocking_filter_flag : 1;
			uint32_t slice_segment_header_extension_present_flag : 1;
			uint32_t RapPicFlag : 1;
			uint32_t IdrPicFlag : 1;
			uint32_t IntraPicFlag : 1;
			uint32_t ReservedBits : 18;
		} bits;
		uint32_t value;
	} slice_parsing_fields;
	uint8_t log2_max_pic_order_cnt_lsb_minus4;
	uint8_t num_short_term_ref_pic_sets;
	uint8_t num_long_term_ref_pic_sps;
	uint8_t num_ref_idx_l0_default_active_minus1;
	uint8_t num_ref_idx_l1_default_active_minus1;
	int8_t pps_beta_offset_div2;
	int8_t pps_tc_offset_div2;
	uint8_t num_extra_slice_header_bits;
	uint32_t st_rps_bits;
	uint32_t va_reserved[4];
} VAPictureParameterBufferHEVC;

typedef struct _VASliceParameterBufferHEVC {
	uint32_t slice_data_size;
	uint32_t slice_data_offset;
	uint32_t slice_data_flag;
	uint32_t slice_data_byte_offset;
	uint32_t slice_segment_address;
	uint8_t RefPicList[2][15];
	union {
		struct {
			uint32_t LastSliceOfPic : 1;
			uint32_t dependent_slice_segment_flag : 1;
			uint32_t slice_type : 2;
			uint32_t color_plane_id : 2;
			uint32_t slice_sao_luma_flag : 1;
			uint32_t slice_sao_chroma_flag : 1;
			uint32_t mvd_l1_zero_flag : 1;
			uint32_t cabac_init_flag : 1;
			uint32_t slice_temporal_mvp_enabled_flag : 1;
			uint32_t slice_deblocking_filter_disabled_flag : 1;
			uint32_t collocated_from_l0_flag : 1;
			uint32_t slice_loop_filter_across_slices_enabled_flag : 1;
			uint32_t reserved : 18;
		} fields;
		uint32_t value;
	} LongSliceFlags;
	uint8_t collocated_ref_idx;
	uint8_t num_ref_idx_l0_active_minus1;
	uint8_t num_ref_idx_l1_active_minus1;
	int8_t slice_qp_delta;
	int8_t slice_cb_qp_offset;
	int8_t slice_cr_qp_offset;
	int8_t slice_beta_offset_div2;
	int8_t slice_tc_offset_div2;
	uint8_t luma_log2_weight_denom;
	int8_t delta_chroma_log2_weight_denom;
	int8_t delta_luma_weight_l0[15];
	int8_t luma_offset_l0[15];
	int8_t delta_chroma_weight_l0[15][2];
	int8_t ChromaOffsetL0[15][2];
	int8_t delta_luma_weight_l1[15];
	int8_t luma_offset_l1[15];
	int8_t delta_chroma_weight_l1[15][2];
	int8_t ChromaOffsetL1[15][2];
	uint8_t five_minus_max_num_merge_cand;
	uint16_t num_entry_point_offsets;
	uint16_t entry_offset_to_subset_array;
	uint16_t slice_data_num_emu_prevn_bytes;
	uint32_t va_reserved[4];
} VASliceParameterBufferHEVC;

typedef struct _VADecPictureParameterBufferVP9 {
	uint16_t frame_width;
	uint16_t frame_height;
	VASurfaceID reference_frames[8];
	union {
		struct {
			uint32_t subsampling_x : 1;
			uint32_t subsampling_y : 1;
			uint32_t frame_type : 1;
			uint32_t show_frame : 1;
			uint32_t error_resilient_mode : 1;
			uint32_t intra_only : 1;
			uint32_t allow_high_precision_mv : 1;
			uint32_t mcomp_filter_type : 3;
			uint32_t frame_parallel_decoding_mode : 1;
			uint32_t reset_frame_context : 2;
			uint32_t refresh_frame_context : 1;
			uint32_t frame_context_idx : 2;
			uint32_t segmentation_enabled : 1;
			uint32_t segmentation_temporal_update : 1;
			uint32_t segmentation_update_map : 1;
			uint32_t last_ref_frame : 3;
			uint32_t last_ref_frame_sign_bias : 1;
			uint32_t golden_ref_frame : 3;
			uint32_t golden_ref_frame_sign_bias : 1;
			uint32_t alt_ref_frame : 3;
			uint32_t alt_ref_frame_sign_bias : 1;
			uint32_t lossless_flag : 1;
		} bits;
		uint32_t value;
	} pic_fields;
	uint8_t filter_level;
	uint8_t sharpness_level;
	uint8_t log2_tile_rows;
	uint8_t log2_tile_columns;
	uint8_t frame_header_length_in_bytes;
	uint16_t first_partition_size;
	uint8_t mb_segment_tree_probs[7];
	uint8_t segment_pred_probs[3];
	uint8_t profile;
	uint8_t bit_depth;
	uint32_t va_reserved[8];
} VADecPictureParameterBufferVP9;

typedef struct _VASegmentParameterVP9 {
	uint16_t segment_flags;
	uint8_t filter_level[4][2];
	int16_t luma_ac_quant_scale;
	int16_t luma_dc_quant_scale;
	int16_t chroma_ac_quant_scale;
	int16_t chroma_dc_quant_scale;
	uint32_t va_reserved[4];
} VASegmentParameterVP9;

typedef struct _VASliceParameterBufferVP9 {
	uint32_t slice_data_size;
	uint32_t slice_data_offset;
	uint32_t slice_data_flag;
	VASegmentParameterVP9 seg_param[8];
	uint32_t va_reserved[4];
} VASliceParameterBufferVP9;

typedef struct _VASegmentationStructAV1 {
	union {
		struct {
			uint32_t enabled : 1;
			uint32_t update_map : 1;
			uint32_t temporal_update : 1;
			uint32_t update_data : 1;
			uint32_t reserved : 28;
		} bits;
		uint32_t value;
	} segment_info_fields;
	int16_t feature_data[8][8];
	uint8_t feature_mask[8];
	uint32_t va_reserved[4];
} VASegmentationStructAV1;

typedef struct _VAFilmGrainStructAV1 {
	union {
		struct {
			uint32_t apply_grain : 1;
			uint32_t chroma_scaling_from_luma : 1;
			uint32_t grain_scaling_minus_8 : 2;
			uint32_t ar_coeff_lag : 2;
			uint32_t ar_coeff_shift_minus_6 : 2;
			uint32_t grain_scale_shift : 2;
			uint32_t overlap_flag : 1;
			uint32_t clip_to_restricted_range : 1;
			uint32_t reserved : 20;
		} bits;
		uint32_t value;
	} film_grain_info_fields;
	uint16_t grain_seed;
	uint8_t num_y_points;
	uint8_t point_y_value[14];
	uint8_t point_y_scaling[14];
	uint8_t num_cb_points;
	uint8_t point_cb_value[10];
	uint8_t point_cb_scaling[10];
	uint8_t num_cr_points;
	uint8_t point_cr_value[10];
	uint8_t point_cr_scaling[10];
	int8_t ar_coeffs_y[24];
	int8_t ar_coeffs_cb[25];
	int8_t ar_coeffs_cr[25];
	uint8_t cb_mult;
	uint8_t cb_luma_mult;
	uint16_t cb_offset;
	uint8_t cr_mult;
	uint8_t cr_luma_mult;
	uint16_t cr_offset;
	uint32_t va_reserved[4];
} VAFilmGrainStructAV1;

typedef enum {
	VAAV1TransformationIdentity = 0,
	VAAV1TransformationTranslation = 1,
	VAAV1TransformationRotzoom = 2,
	VAAV1TransformationAffine = 3,
	VAAV1TransformationCount
} VAAV1TransformationType;

typedef struct _VAWarpedMotionParamsAV1 {
	VAAV1TransformationType wmtype;
	int32_t wmmat[8];
	uint8_t invalid;
	uint32_t va_reserved[4];
} VAWarpedMotionParamsAV1;

typedef struct _VADecPictureParameterBufferAV1 {
	uint8_t profile;
	uint8_t order_hint_bits_minus_1;
	uint8_t bit_depth_idx;
	uint8_t matrix_coefficients;
	union {
		struct {
			uint32_t still_picture : 1;
			uint32_t use_128x128_superblock : 1;
			uint32_t enable_filter_intra : 1;
			uint32_t enable_intra_edge_filter : 1;
			uint32_t enable_interintra_compound : 1;
			uint32_t enable_masked_compound : 1;
			uint32_t enable_dual_filter : 1;
			uint32_t enable_order_hint : 1;
			uint32_t enable_jnt_comp : 1;
			uint32_t enable_cdef : 1;
			uint32_t mono_chrome : 1;
			uint32_t color_range : 1;
			uint32_t subsampling_x : 1;
			uint32_t subsampling_y : 1;
			uint32_t chroma_sample_position : 1;
			uint32_t film_grain_params_present : 1;
			uint32_t reserved : 16;
		} fields;
		uint32_t value;
	} seq_info_fields;
	VASurfaceID current_frame;
	VASurfaceID current_display_picture;
	uint8_t anchor_frames_num;
	VASurfaceID *anchor_frames_list;
	uint16_t frame_width_minus1;
	uint16_t frame_height_minus1;
	uint16_t output_frame_width_in_tiles_minus_1;
	uint16_t output_frame_height_in_tiles_minus_1;
	VASurfaceID ref_frame_map[8];
	uint8_t ref_frame_idx[7];
	uint8_t primary_ref_frame;
	uint8_t order_hint;
	VASegmentationStructAV1 seg_info;
	VAFilmGrainStructAV1 film_grain_info;
	uint8_t tile_cols;
	uint8_t tile_rows;
	uint16_t width_in_sbs_minus_1[63];
	uint16_t height_in_sbs_minus_1[63];
	uint16_t tile_count_minus_1;
	uint16_t context_update_tile_id;
	union {
		struct {
			uint32_t frame_type : 2;
			uint32_t show_frame : 1;
			uint32_t showable_frame : 1;
			uint32_t error_resilient_mode : 1;
			uint32_t disable_cdf_update : 1;
			uint32_t allow_screen_content_tools : 1;
			uint32_t force_integer_mv : 1;
			uint32_t allow_intrabc : 1;
			uint32_t use_superres : 1;
			uint32_t allow_high_precision_mv : 1;
			uint32_t is_motion_mode_switchable : 1;
			uint32_t use_ref_frame_mvs : 1;
			uint32_t disable_frame_end_update_cdf : 1;
			uint32_t uniform_tile_spacing_flag : 1;
			uint32_t allow_warped_motion : 1;
			uint32_t large_scale_tile : 1;
			uint32_t reserved : 15;
		} bits;
		uint32_t value;
	} pic_info_fields;
	uint8_t superres_scale_denominator;
	uint8_t interp_filter;
	uint8_t filter_level[2];
	uint8_t filter_level_u;
	uint8_t filter_level_v;
	union {
		struct {
			uint8_t sharpness_level : 3;
			uint8_t mode_ref_delta_enabled : 1;
			uint8_t mode_ref_delta_update : 1;
			uint8_t reserved : 3;
		} bits;
		uint8_t value;
	} loop_filter_info_fields;
	int8_t ref_deltas[8];
	int8_t mode_deltas[2];
	uint8_t base_qindex;
	int8_t y_dc_delta_q;
	int8_t u_dc_delta_q;
	int8_t u_ac_delta_q;
	int8_t v_dc_delta_q;
	int8_t v_ac_delta_q;
	union {
		struct {
			uint16_t using_qmatrix : 1;
			uint16_t qm_y : 4;
			uint16_t qm_u : 4;
			uint16_t qm_v : 4;
			uint16_t reserved : 3;
		} bits;
		uint16_t value;
	} qmatrix_fields;
	union {
		struct {
			uint32_t delta_q_present_flag : 1;
			uint32_t log2_delta_q_res : 2;
			uint32_t delta_lf_present_flag : 1;
			uint32_t log2_delta_lf_res : 2;
			uint32_t delta_lf_multi : 1;
			uint32_t tx_mode : 2;
			uint32_t reference_select : 1;
			uint32_t reduced_tx_set_used : 1;
			uint32_t skip_mode_present : 1;
			uint32_t reserved : 20;
		} bits;
		uint32_t value;
	} mode_control_fields;
	uint8_t cdef_damping_minus_3;
	uint8_t cdef_bits;
	uint8_t cdef_y_strengths[8];
	uint8_t cdef_uv_strengths[8];
	union {
		struct {
			uint16_t yframe_restoration_type : 2;
			uint16_t cbframe_restoration_type : 2;
			uint16_t crframe_restoration_type : 2;
			uint16_t lr_unit_shift : 2;
			uint16_t lr_uv_shift : 1;
			uint16_t reserved : 7;
		} bits;
		uint16_t value;
	} loop_restoration_fields;
	VAWarpedMotionParamsAV1 wm[7];
	uint32_t va_reserved[8];
} VADecPictureParameterBufferAV1;

typedef struct _VASliceParameterBufferAV1 {
	uint32_t slice_data_size;
	uint32_t slice_data_offset;
	uint32_t slice_data_flag;
	uint16_t tile_row;
	uint16_t tile_column;
	uint16_t tg_start;
	uint16_t tg_end;
	uint8_t anchor_frame_idx;
	uint16_t tile_idx_in_tile_list;
	uint32_t va_reserved[4];
} VASliceParameterBufferAV1;

struct drm_state {
	int fd;
	int auth_type;
};

typedef struct VADriverContext *VADriverContextP;

struct VADriverVTable {
	VAStatus (*vaTerminate)(VADriverContextP ctx);
	VAStatus (*vaQueryConfigProfiles)(VADriverContextP ctx, VAProfile *profile_list, int *num_profiles);
	VAStatus (*vaQueryConfigEntrypoints)(VADriverContextP ctx, VAProfile profile,
					     VAEntrypoint *entrypoint_list, int *num_entrypoints);
	VAStatus (*vaGetConfigAttributes)(VADriverContextP ctx, VAProfile profile, VAEntrypoint entrypoint,
					  VAConfigAttrib *attrib_list, int num_attribs);
	VAStatus (*vaCreateConfig)(VADriverContextP ctx, VAProfile profile, VAEntrypoint entrypoint,
				   VAConfigAttrib *attrib_list, int num_attribs, VAConfigID *config_id);
	VAStatus (*vaDestroyConfig)(VADriverContextP ctx, VAConfigID config_id);
	VAStatus (*vaQueryConfigAttributes)(VADriverContextP ctx, VAConfigID config_id, VAProfile *profile,
					    VAEntrypoint *entrypoint, VAConfigAttrib *attrib_list,
					    int *num_attribs);
	VAStatus (*vaCreateSurfaces)(VADriverContextP ctx, int width, int height, int format,
				     int num_surfaces, VASurfaceID *surfaces);
	VAStatus (*vaDestroySurfaces)(VADriverContextP ctx, VASurfaceID *surface_list, int num_surfaces);
	VAStatus (*vaCreateContext)(VADriverContextP ctx, VAConfigID config_id, int picture_width,
				    int picture_height, int flag, VASurfaceID *render_targets,
				    int num_render_targets, VAContextID *context);
	VAStatus (*vaDestroyContext)(VADriverContextP ctx, VAContextID context);
	VAStatus (*vaCreateBuffer)(VADriverContextP ctx, VAContextID context, VABufferType type,
				   unsigned int size, unsigned int num_elements, void *data,
				   VABufferID *buf_id);
	VAStatus (*vaBufferSetNumElements)(VADriverContextP ctx, VABufferID buf_id, unsigned int num_elements);
	VAStatus (*vaMapBuffer)(VADriverContextP ctx, VABufferID buf_id, void **pbuf);
	VAStatus (*vaUnmapBuffer)(VADriverContextP ctx, VABufferID buf_id);
	VAStatus (*vaDestroyBuffer)(VADriverContextP ctx, VABufferID buffer_id);
	VAStatus (*vaBeginPicture)(VADriverContextP ctx, VAContextID context, VASurfaceID render_target);
	VAStatus (*vaRenderPicture)(VADriverContextP ctx, VAContextID context, VABufferID *buffers,
				    int num_buffers);
	VAStatus (*vaEndPicture)(VADriverContextP ctx, VAContextID context);
	VAStatus (*vaSyncSurface)(VADriverContextP ctx, VASurfaceID render_target);
	VAStatus (*vaQuerySurfaceStatus)(VADriverContextP ctx, VASurfaceID render_target,
					 VASurfaceStatus *status);
	VAStatus (*vaQuerySurfaceError)(VADriverContextP ctx, VASurfaceID render_target,
					VAStatus error_status, void **error_info);
	VAStatus (*vaPutSurface)(VADriverContextP ctx, VASurfaceID surface, void *draw,
				 short srcx, short srcy, unsigned short srcw, unsigned short srch,
				 short destx, short desty, unsigned short destw, unsigned short desth,
				 VARectangle *cliprects, unsigned int number_cliprects, unsigned int flags);
	VAStatus (*vaQueryImageFormats)(VADriverContextP ctx, VAImageFormat *format_list, int *num_formats);
	VAStatus (*vaCreateImage)(VADriverContextP ctx, VAImageFormat *format, int width, int height,
				  VAImage *image);
	VAStatus (*vaDeriveImage)(VADriverContextP ctx, VASurfaceID surface, VAImage *image);
	VAStatus (*vaDestroyImage)(VADriverContextP ctx, VAImageID image);
	VAStatus (*vaSetImagePalette)(VADriverContextP ctx, VAImageID image, unsigned char *palette);
	VAStatus (*vaGetImage)(VADriverContextP ctx, VASurfaceID surface, int x, int y,
			       unsigned int width, unsigned int height, VAImageID image);
	VAStatus (*vaPutImage)(VADriverContextP ctx, VASurfaceID surface, VAImageID image,
			       int src_x, int src_y, unsigned int src_width, unsigned int src_height,
			       int dest_x, int dest_y, unsigned int dest_width, unsigned int dest_height);
	VAStatus (*vaQuerySubpictureFormats)(VADriverContextP ctx, VAImageFormat *format_list,
					     unsigned int *flags, unsigned int *num_formats);
	VAStatus (*vaCreateSubpicture)(VADriverContextP ctx, VAImageID image, VASubpictureID *subpicture);
	VAStatus (*vaDestroySubpicture)(VADriverContextP ctx, VASubpictureID subpicture);
	VAStatus (*vaSetSubpictureImage)(VADriverContextP ctx, VASubpictureID subpicture, VAImageID image);
	VAStatus (*vaSetSubpictureChromakey)(VADriverContextP ctx, VASubpictureID subpicture,
					     unsigned int chromakey_min, unsigned int chromakey_max,
					     unsigned int chromakey_mask);
	VAStatus (*vaSetSubpictureGlobalAlpha)(VADriverContextP ctx, VASubpictureID subpicture,
					       float global_alpha);
	VAStatus (*vaAssociateSubpicture)(VADriverContextP ctx, VASubpictureID subpicture,
					  VASurfaceID *target_surfaces, int num_surfaces,
					  int16_t src_x, int16_t src_y, uint16_t src_width, uint16_t src_height,
					  int16_t dest_x, int16_t dest_y, uint16_t dest_width, uint16_t dest_height,
					  uint32_t flags);
	VAStatus (*vaDeassociateSubpicture)(VADriverContextP ctx, VASubpictureID subpicture,
					    VASurfaceID *target_surfaces, int num_surfaces);
	VAStatus (*vaQueryDisplayAttributes)(VADriverContextP ctx, VADisplayAttribute *attr_list,
					     int *num_attributes);
	VAStatus (*vaGetDisplayAttributes)(VADriverContextP ctx, VADisplayAttribute *attr_list,
					   int num_attributes);
	VAStatus (*vaSetDisplayAttributes)(VADriverContextP ctx, VADisplayAttribute *attr_list,
					   int num_attributes);
	VAStatus (*vaBufferInfo)(VADriverContextP ctx, VABufferID buf_id, VABufferType *type,
				 unsigned int *size, unsigned int *num_elements);
	VAStatus (*vaCreateSurfaces2)(VADriverContextP ctx, unsigned int format, unsigned int width,
				      unsigned int height, VASurfaceID *surfaces, unsigned int num_surfaces,
				      VASurfaceAttrib *attrib_list, unsigned int num_attribs);
	VAStatus (*vaQuerySurfaceAttributes)(VADriverContextP ctx, VAConfigID config,
					     VASurfaceAttrib *attrib_list, unsigned int *num_attribs);
	VAStatus (*vaAcquireBufferHandle)(VADriverContextP ctx, VABufferID buf_id, VABufferInfo *buf_info);
	VAStatus (*vaReleaseBufferHandle)(VADriverContextP ctx, VABufferID buf_id);
	VAStatus (*vaExportSurfaceHandle)(VADriverContextP ctx, VASurfaceID surface_id, uint32_t mem_type,
					  uint32_t flags, void *descriptor);
};

struct VADriverContext {
	void *pDriverData;
	struct VADriverVTable *vtable;
	int version_major;
	int version_minor;
	int max_profiles;
	int max_entrypoints;
	int max_attributes;
	int max_image_formats;
	int max_subpic_formats;
	int max_display_attributes;
	const char *str_vendor;
	void *handle;
	void *drm_state;
};

#endif /* KOSM_VDEC_VA_COMPAT_H */
