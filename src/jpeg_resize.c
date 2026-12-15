#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <string.h>
#include <setjmp.h>
#include <jpeglib.h>
#include <jerror.h>

#ifndef LIBJPEG_TURBO_VERSION
#error Sovereignty requires libjpeg-turbo for scaled IDCT decoding
#endif

typedef size_t (*read_bytes)(void *, unsigned char *, size_t);
typedef int (*write_bytes)(void *, const unsigned char *, size_t);
typedef void (*report_error)(void *, const char *);

struct resize {
    struct jpeg_decompress_struct in;
    struct jpeg_compress_struct out;
    struct jpeg_error_mgr error;
    struct jpeg_source_mgr source;
    struct jpeg_destination_mgr destination;
    jmp_buf failed;
    void *context;
    read_bytes read;
    write_bytes write;
    report_error report;
    /* These are streaming I/O chunks, independent of the file and image sizes. */
    JOCTET input[BUFSIZ];
    JOCTET output[BUFSIZ];
};

static void on_error(j_common_ptr codec) {
    struct resize *state = codec->client_data;
    char message[JMSG_LENGTH_MAX]; /* Required by libjpeg's format_message ABI. */
    (*codec->err->format_message)(codec, message);
    state->report(state->context, message);
    longjmp(state->failed, 1);
}

static void input_init(j_decompress_ptr codec) { (void)codec; }

static boolean input_fill(j_decompress_ptr codec) {
    struct resize *state = codec->client_data;
    size_t size = state->read(state->context, state->input, sizeof state->input);
    if (!size) ERREXIT(codec, JERR_INPUT_EOF);
    codec->src->next_input_byte = state->input;
    codec->src->bytes_in_buffer = size;
    return TRUE;
}

static void input_skip(j_decompress_ptr codec, long count) {
    if (count <= 0) return;
    while ((unsigned long)count > codec->src->bytes_in_buffer) {
        count -= (long)codec->src->bytes_in_buffer;
        input_fill(codec);
    }
    codec->src->next_input_byte += (size_t)count;
    codec->src->bytes_in_buffer -= (size_t)count;
}

static void input_end(j_decompress_ptr codec) { (void)codec; }

static void output_init(j_compress_ptr codec) {
    struct resize *state = codec->client_data;
    codec->dest->next_output_byte = state->output;
    codec->dest->free_in_buffer = sizeof state->output;
}

static void output_end(j_compress_ptr codec) {
    struct resize *state = codec->client_data;
    size_t size = sizeof state->output - codec->dest->free_in_buffer;
    if (size && !state->write(state->context, state->output, size))
        ERREXIT(codec, JERR_FILE_WRITE);
}

static boolean output_fill(j_compress_ptr codec) {
    struct resize *state = codec->client_data;
    if (!state->write(state->context, state->output, sizeof state->output))
        ERREXIT(codec, JERR_FILE_WRITE);
    output_init(codec);
    return TRUE;
}

static uint16_t tiff16(const JOCTET *p, int little) {
    return little ? (uint16_t)(p[0] | p[1] << 8) : (uint16_t)(p[0] << 8 | p[1]);
}

static uint32_t tiff32(const JOCTET *p, int little) {
    return little ? (uint32_t)tiff16(p + 2, 1) << 16 | tiff16(p, 1)
                  : (uint32_t)tiff16(p, 0) << 16 | tiff16(p + 2, 0);
}

static unsigned int orientation(jpeg_saved_marker_ptr marker) {
    for (; marker; marker = marker->next) {
        if (marker->marker != JPEG_APP0 + 1 || marker->data_length < 14 ||
            memcmp(marker->data, "Exif\0\0", 6) != 0)
            continue;
        const JOCTET *tiff = marker->data + 6;
        size_t size = marker->data_length - 6;
        int little = tiff[0] == 'I' && tiff[1] == 'I';
        if ((!little && !(tiff[0] == 'M' && tiff[1] == 'M')) || tiff16(tiff + 2, little) != 42)
            continue;
        uint32_t offset = tiff32(tiff + 4, little);
        if (offset > size - 2) continue;
        unsigned int entries = tiff16(tiff + offset, little);
        const JOCTET *entry = tiff + offset + 2;
        if (entries > (size - offset - 2) / 12) continue;
        for (; entries; --entries, entry += 12) {
            if (tiff16(entry, little) != 0x0112 || tiff16(entry + 2, little) != 3 ||
                tiff32(entry + 4, little) != 1)
                continue;
            unsigned int value = tiff16(entry + 8, little);
            if (value >= 1 && value <= 8) return value;
        }
    }
    return 1;
}

static void write_orientation(j_compress_ptr codec, unsigned int value) {
    if (value == 1) return;
    /* Minimal EXIF TIFF with just the orientation tag. Keeping the orientation in
       metadata lets even transposed JPEGs stream without buffering a raster. */
    const JOCTET exif[] = {
        'E', 'x', 'i', 'f', 0, 0, 'I', 'I', 42, 0, 8, 0, 0, 0,
        1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, (JOCTET)value, 0, 0, 0,
        0, 0, 0, 0
    };
    jpeg_write_marker(codec, JPEG_APP0 + 1, exif, sizeof exif);
}

static double sample_position(JDIMENSION index, JDIMENSION source, JDIMENSION target) {
    double position = ((double)index + 0.5) * source / target - 0.5;
    if (position < 0) return 0;
    return position < source - 1 ? position : source - 1;
}

static unsigned int channel(const JSAMPLE *pixel, unsigned int c, int cmyk, int adobe) {
    if (!cmyk) return pixel[c];
    return adobe ? (unsigned int)pixel[c] * pixel[3] / 255
                 : (255u - pixel[c]) * (255u - pixel[3]) / 255;
}

/* Returns 1 for a resized JPEG, 0 when the original is already small enough,
   and -1 for failure. Both callbacks run synchronously on the caller's thread. */
int muni_jpeg_resize(void *context, read_bytes read, write_bytes write,
                     report_error report, unsigned int width) {
    struct resize *state = calloc(1, sizeof *state);
    if (!state) { report(context, "Allocate JPEG resize state"); return -1; }
    state->context = context;
    state->read = read;
    state->write = write;
    state->report = report;
    state->in.err = jpeg_std_error(&state->error);
    state->out.err = &state->error;
    state->error.error_exit = on_error;
    state->in.client_data = state;
    state->out.client_data = state;
    if (setjmp(state->failed)) {
        jpeg_destroy_compress(&state->out);
        jpeg_destroy_decompress(&state->in);
        free(state);
        return -1;
    }
    jpeg_create_decompress(&state->in);
    state->source.init_source = input_init;
    state->source.fill_input_buffer = input_fill;
    state->source.skip_input_data = input_skip;
    state->source.resync_to_restart = jpeg_resync_to_restart;
    state->source.term_source = input_end;
    state->in.src = &state->source;
    /* JPEG APP segments have an unsigned 16-bit length including the length field. */
    jpeg_save_markers(&state->in, JPEG_APP0 + 1, UINT16_MAX - 2);
    jpeg_read_header(&state->in, TRUE);
    unsigned int direction = orientation(state->in.marker_list);
    JDIMENSION display_width = direction >= 5 ? state->in.image_height : state->in.image_width;
    JDIMENSION display_height = direction >= 5 ? state->in.image_width : state->in.image_height;
    if (display_width <= width) {
        jpeg_destroy_decompress(&state->in);
        free(state);
        return 0;
    }
    JDIMENSION height = (JDIMENSION)((uint64_t)display_height * width / display_width);
    if (height == 0) height = 1;
    JDIMENSION target_width = direction >= 5 ? height : width;
    JDIMENSION target_height = direction >= 5 ? width : height;
    int cmyk = state->in.jpeg_color_space == JCS_CMYK || state->in.jpeg_color_space == JCS_YCCK;
    state->in.out_color_space = cmyk ? JCS_CMYK : JCS_RGB;
    int adobe = state->in.saw_Adobe_marker;
    /* libjpeg-turbo decodes at all n/8 scales up to full size. Choose the
       smallest decoded rectangle that covers the exact output dimensions. */
    state->in.scale_denom = 8;
    for (unsigned int n = 1; n <= 8; ++n) {
        state->in.scale_num = n;
        jpeg_calc_output_dimensions(&state->in);
        if (state->in.output_width >= target_width && state->in.output_height >= target_height) break;
    }
    jpeg_start_decompress(&state->in);

    jpeg_create_compress(&state->out);
    state->destination.init_destination = output_init;
    state->destination.empty_output_buffer = output_fill;
    state->destination.term_destination = output_end;
    state->out.dest = &state->destination;
    state->out.image_width = target_width;
    state->out.image_height = target_height;
    state->out.input_components = 3;
    state->out.in_color_space = JCS_RGB;
    jpeg_set_defaults(&state->out);
    jpeg_set_quality(&state->out, 83, TRUE);
    jpeg_start_compress(&state->out, TRUE);
    write_orientation(&state->out, direction);

    unsigned int components = (unsigned int)state->in.output_components;
    JSAMPARRAY rows = (*state->in.mem->alloc_sarray)((j_common_ptr)&state->in, JPOOL_IMAGE,
                                                    state->in.output_width * components, 2);
    JSAMPROW previous = rows[0], current = rows[1];
    JSAMPARRAY line = (*state->out.mem->alloc_sarray)((j_common_ptr)&state->out, JPOOL_IMAGE,
                                                    target_width * 3, 1);
    for (JDIMENSION y = 0; y < target_height; ++y) {
        double sy = sample_position(y, state->in.output_height, target_height);
        JDIMENSION y0 = (JDIMENSION)sy;
        JDIMENSION y1 = y0 + (sy > y0);
        while (state->in.output_scanline <= y1) {
            JSAMPROW next = previous;
            previous = current;
            current = next;
            jpeg_read_scanlines(&state->in, &current, 1);
        }
        JSAMPROW first = y0 == y1 ? current : previous;
        double fy = sy - y0;
        for (JDIMENSION x = 0; x < target_width; ++x) {
            double sx = sample_position(x, state->in.output_width, target_width);
            JDIMENSION x0 = (JDIMENSION)sx;
            JDIMENSION x1 = x0 + (sx > x0);
            double fx = sx - x0;
            for (unsigned int c = 0; c < 3; ++c) {
                double a = channel(first + x0 * components, c, cmyk, adobe) * (1 - fx)
                         + channel(first + x1 * components, c, cmyk, adobe) * fx;
                double b = channel(current + x0 * components, c, cmyk, adobe) * (1 - fx)
                         + channel(current + x1 * components, c, cmyk, adobe) * fx;
                line[0][3 * x + c] = (JSAMPLE)(a * (1 - fy) + b * fy + 0.5);
            }
        }
        jpeg_write_scanlines(&state->out, line, 1);
        if (y == 0) {
            output_end(&state->out);
            output_init(&state->out);
        }
    }
    while (state->in.output_scanline < state->in.output_height)
        jpeg_read_scanlines(&state->in, &current, 1);
    jpeg_finish_decompress(&state->in);
    jpeg_finish_compress(&state->out);
    jpeg_destroy_compress(&state->out);
    jpeg_destroy_decompress(&state->in);
    free(state);
    return 1;
}
