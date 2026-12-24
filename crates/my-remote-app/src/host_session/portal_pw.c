// Optional Linux helper. Only the portal-provided socket and node are used.
// All output records are little endian. Never send cursor coordinates.
#include <pipewire/pipewire.h>
#include <spa/param/video/format-utils.h>
#include <spa/param/buffers.h>
#include <sys/prctl.h>
#include <signal.h>
#include <unistd.h>
#include <endian.h>

static struct pw_main_loop *loop;
static struct pw_stream *stream;
static struct spa_video_info_raw video;

static void send_all(const void *data, size_t size) {
    const unsigned char *p = data;
    while (size) {
        ssize_t n = write(1, p, size);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) _exit(1);
        p += n;
        size -= n;
    }
}

static void pointer(struct spa_meta *m) {
    if (!m || !m->data || m->size < sizeof(struct spa_meta_cursor)) return;
    struct spa_meta_cursor *c = m->data;
    uint32_t off = c->bitmap_offset;
    if (!c->id || off < sizeof(*c) || off % 4 || off > m->size ||
        m->size - off < sizeof(struct spa_meta_bitmap)) return;
    struct spa_meta_bitmap *b = SPA_PTROFF(c, off, struct spa_meta_bitmap);
    uint32_t w = b->size.width, h = b->size.height;
    if (!w || !h || w > 384 || h > 384 || b->stride < (int)w*4 ||
        b->offset < sizeof(*b) || (uint64_t)b->offset +
        (uint64_t)(h-1)*b->stride + w*4 > m->size - off) return;
    if (b->format != SPA_VIDEO_FORMAT_RGBA && b->format != SPA_VIDEO_FORMAT_BGRA) return;
    int x = SPA_CLAMP(c->hotspot.x, 0, (int)w-1);
    int y = SPA_CLAMP(c->hotspot.y, 0, (int)h-1);
    uint32_t tag[] = {0, htole32(1)};
    uint16_t fields[] = {htole16(w), htole16(h), htole16(x), htole16(y)};
    static uint8_t rgba[384*384*4];
    for (unsigned i=0; i<h; ++i) {
        uint8_t *row = rgba + i*w*4;
        memcpy(row, SPA_PTROFF(b, b->offset+(size_t)i*b->stride, void), w*4);
        if (b->format == SPA_VIDEO_FORMAT_BGRA)
            for (unsigned j=0; j<w*4; j+=4) {
                uint8_t tmp = row[j]; row[j] = row[j+2]; row[j+2] = tmp;
            }
    }
    send_all(tag, sizeof tag);
    send_all(fields, sizeof fields);
    send_all(rgba, w*h*4);
}

static void process(void *unused) {
    struct pw_buffer *buf = pw_stream_dequeue_buffer(stream);
    if (!buf) return;
    struct spa_buffer *b = buf->buffer;
    pointer(spa_buffer_find_meta(b, SPA_META_Cursor));
    unsigned w = video.size.width, h = video.size.height;
    if (w && h && w <= 8192 && h <= 8192 && b->n_datas == 1) {
        struct spa_data *d = b->datas;
        struct spa_chunk *c = d->chunk;
        if (d->data && c && c->size && c->stride >= (int)w*4 &&
            !(c->flags & SPA_CHUNK_FLAG_CORRUPTED) &&
            (uint64_t)c->offset + c->size <= d->maxsize &&
            (uint64_t)c->stride*(h-1) + w*4 <= c->size) {
            const uint8_t *p = SPA_PTROFF(d->data, c->offset, uint8_t);
            uint32_t wh[] = {htole32(w), htole32(h)};
            send_all(wh, sizeof wh);
            if (c->stride == (int)w*4) send_all(p, w*h*4);
            else for (unsigned i=0; i<h; ++i) send_all(p+(size_t)i*c->stride,w*4);
        }
    }
    pw_stream_queue_buffer(stream, buf);
}

static void format(void *unused, uint32_t id, const struct spa_pod *param) {
    if (id != SPA_PARAM_Format || !param) return;
    if (spa_format_video_raw_parse(param, &video) < 0) _exit(2);
    uint8_t mem[1024];
    struct spa_pod_builder builder = SPA_POD_BUILDER_INIT(mem, sizeof mem);
    int size = sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + 384*384*4;
    const struct spa_pod *params[] = {
        spa_pod_builder_add_object(&builder, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
            SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Cursor),
            SPA_PARAM_META_size, SPA_POD_CHOICE_RANGE_Int(size, (int)sizeof(struct spa_meta_cursor), size)),
        spa_pod_builder_add_object(&builder, SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
            SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int(1 << SPA_DATA_MemFd))
    };
    if (pw_stream_update_params(stream, params, 2) < 0) _exit(3);
}

static void state(void *unused, enum pw_stream_state old, enum pw_stream_state now, const char *err) {
    if (now == PW_STREAM_STATE_ERROR || (now == PW_STREAM_STATE_UNCONNECTED && old != now)) {
        if (err) fprintf(stderr,"PipeWire: %s\n",err);
        pw_main_loop_quit(loop);
    }
}

int main(int argc, char **argv) {
    if (argc != 3 || prctl(PR_SET_PDEATHSIG, SIGTERM) || getppid() == 1) return 1;
    pw_init(NULL,NULL);
    loop = pw_main_loop_new(NULL);
    if (!loop) return 2;
    struct pw_context *ctx = pw_context_new(pw_main_loop_get_loop(loop),NULL,0);
    if (!ctx) return 3;
    struct pw_core *core = pw_context_connect_fd(ctx, atoi(argv[1]), NULL, 0);
    if (!core) return 4;
    stream = pw_stream_new(core,"Lucidesk portal", NULL);
    if (!stream) return 5;
    static const struct pw_stream_events events = {
        PW_VERSION_STREAM_EVENTS, .process=process, .param_changed=format, .state_changed=state
    };
    struct spa_hook listener = {0};
    pw_stream_add_listener(stream,&listener,&events,NULL);
    uint8_t mem[1024];
    struct spa_pod_builder builder = SPA_POD_BUILDER_INIT(mem,sizeof mem);
    const struct spa_pod *params[] = {
        spa_pod_builder_add_object(&builder,SPA_TYPE_OBJECT_Format,SPA_PARAM_EnumFormat,
            SPA_FORMAT_mediaType,SPA_POD_Id(SPA_MEDIA_TYPE_video),
            SPA_FORMAT_mediaSubtype,SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
            SPA_FORMAT_VIDEO_format,SPA_POD_CHOICE_ENUM_Id(3,SPA_VIDEO_FORMAT_BGRx,SPA_VIDEO_FORMAT_BGRx,SPA_VIDEO_FORMAT_BGRA))
    };
    if (pw_stream_connect(stream,PW_DIRECTION_INPUT, (uint32_t)strtoul(argv[2],NULL,10),
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS, params,1) < 0) return 6;
    pw_main_loop_run(loop);
    return 0;
}
