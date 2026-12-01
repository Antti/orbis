// A private queue shares winit's connection. An independent pointer records
// the button serial for the window that initiated the gesture.
#include "source.h"
#include <stdint.h>
#include <unistd.h>
#include <wayland-client.h>

struct seat {
    struct seat *next;
    struct wayland *owner;
    struct wl_seat *seat;
    struct wl_pointer *pointer;
    uint32_t id, press;
    bool focused;
};

struct wayland {
    struct source base;
    struct wl_display *display;
    struct wl_surface *origin;
    struct wl_event_queue *queue;
    struct wl_registry *registry;
    struct wl_data_device_manager *manager;
    struct wl_data_device *device;
    struct wl_data_source *source;
    struct seat *seats;
    // The same URI may be requested by more than one consumer.
    int pipes[16];
    size_t count;
    bool finished;
};

static void enter(void *data, struct wl_pointer *p, uint32_t serial, struct wl_surface *surface,
                  wl_fixed_t x, wl_fixed_t y) {
    struct seat *s = data;
    s->focused = surface == s->owner->origin;
}
static void leave(void *data, struct wl_pointer *p, uint32_t serial, struct wl_surface *surface) {
    struct seat *s = data;
    s->focused = false;
    s->press = 0;
}
static void button(void *data, struct wl_pointer *p, uint32_t serial, uint32_t time,
                   uint32_t button, uint32_t state) {
    struct seat *s = data;
    if (button == 0x110) // Linux BTN_LEFT
        s->press = s->focused && state == WL_POINTER_BUTTON_STATE_PRESSED ? serial : 0;
}
static void motion(void *d, struct wl_pointer *p, uint32_t t, wl_fixed_t x, wl_fixed_t y) {}
static void axis(void *d, struct wl_pointer *p, uint32_t t, uint32_t a, wl_fixed_t v) {}
static const struct wl_pointer_listener pointer_events = {
    .enter = enter, .leave = leave, .motion = motion, .button = button, .axis = axis
};
static void capabilities(void *data, struct wl_seat *seat, uint32_t caps) {
    struct seat *s = data;
    if ((caps & WL_SEAT_CAPABILITY_POINTER) && !s->pointer) {
        s->pointer = wl_seat_get_pointer(seat);
        wl_pointer_add_listener(s->pointer, &pointer_events, s);
    } else if (!(caps & WL_SEAT_CAPABILITY_POINTER) && s->pointer) {
        wl_pointer_destroy(s->pointer);
        s->pointer = NULL;
        s->press = 0;
    }
}
static const struct wl_seat_listener seat_events = {.capabilities = capabilities};
static void global(void *data, struct wl_registry *reg, uint32_t id, const char *iface, uint32_t version) {
    struct wayland *w = data;
    if (!strcmp(iface, wl_seat_interface.name)) {
        struct seat *s = calloc(1, sizeof(*s));
        if (!s) return;
        s->id = id; s->owner = w; s->next = w->seats; w->seats = s;
        // Version 1 sends exactly the pointer and seat events handled above.
        s->seat = wl_registry_bind(reg, id, &wl_seat_interface, 1);
        wl_seat_add_listener(s->seat, &seat_events, s);
    } else if (!strcmp(iface, wl_data_device_manager_interface.name) && version >= 3 && !w->manager) {
        w->manager = wl_registry_bind(reg, id, &wl_data_device_manager_interface, 3);
    }
}
static void remove_global(void *data, struct wl_registry *reg, uint32_t id) {
    struct wayland *w = data;
    for (struct seat **it = &w->seats; *it; it = &(*it)->next) {
        struct seat *s = *it;
        if (s->id != id) continue;
        *it = s->next;
        if (s->pointer) wl_pointer_destroy(s->pointer);
        wl_seat_destroy(s->seat);
        free(s);
        return;
    }
}
static const struct wl_registry_listener globals = {.global = global, .global_remove = remove_global};

static void target(void *d, struct wl_data_source *s, const char *mime) {}
static void send_uri(void *data, struct wl_data_source *s, const char *mime, int fd) {
    struct wayland *w = data;
    if (strcmp(mime, "text/uri-list") || w->count == sizeof(w->pipes)/sizeof(*w->pipes)) {
        close(fd);
        return;
    }
    w->pipes[w->count++] = fd;
    w->base.requested = true;
}
static void cancelled(void *data, struct wl_data_source *s) { ((struct wayland *)data)->base.active = false; }
static void dropped(void *d, struct wl_data_source *s) {}
static void finished(void *d, struct wl_data_source *s) { ((struct wayland *)d)->finished = true; }
static void action(void *d, struct wl_data_source *s, uint32_t result) {}
static const struct wl_data_source_listener source_events = {
    .target = target, .send = send_uri, .cancelled = cancelled,
    .dnd_drop_performed = dropped, .dnd_finished = finished, .action = action
};

static void end(struct source *base) {
    struct wayland *w = (struct wayland *)base;
    if (w->source) { wl_data_source_destroy(w->source); w->source = NULL; }
    if (w->device) { wl_data_device_release(w->device); w->device = NULL; }
    while (w->count) close(w->pipes[--w->count]);
    w->finished = false;
    wl_display_flush(w->display);
}
static bool begin(struct source *base) {
    struct wayland *w = (struct wayland *)base;
    wl_display_dispatch_queue_pending(w->display, w->queue);
    if (!w->manager) return false;
    for (struct seat *s = w->seats; s; s = s->next) {
        if (!s->press) continue;
        w->source = wl_data_device_manager_create_data_source(w->manager);
        wl_data_source_add_listener(w->source, &source_events, w);
        wl_data_source_offer(w->source, "text/uri-list");
        wl_data_source_set_actions(w->source, WL_DATA_DEVICE_MANAGER_DND_ACTION_COPY);
        w->device = wl_data_device_manager_get_data_device(w->manager, s->seat);
        wl_data_device_start_drag(w->device, w->source, w->origin, NULL, s->press);
        s->press = 0;
        wl_display_flush(w->display);
        return true;
    }
    return false;
}
static void dispatch(struct source *base) {
    struct wayland *w = (struct wayland *)base;
    if (wl_display_dispatch_queue_pending(w->display, w->queue) < 0) base->active = false;
    if (base->active && base->uri) {
        while (w->count) {
            int fd = w->pipes[--w->count];
            const char *p = base->uri;
            size_t len = strlen(p);
            while (len) {
                ssize_t n = write(fd, p, len);
                if (n <= 0) break;
                p += n; len -= (size_t)n;
            }
            close(fd);
        }
    }
    if (w->finished && !w->count) base->active = false;
    if (!base->active && w->source) end(base);
}
static void destroy(struct source *base) {
    struct wayland *w = (struct wayland *)base;
    while (w->seats) remove_global(w, w->registry, w->seats->id);
    if (w->manager) wl_data_device_manager_destroy(w->manager);
    wl_registry_destroy(w->registry);
    wl_event_queue_destroy(w->queue);
    free(w);
}
void *orbis_attach_wayland(struct wl_display *display, struct wl_surface *origin) {
    struct wayland *w = calloc(1, sizeof(*w));
    if (!w) return NULL;
    w->base = (struct source){ .begin = begin, .dispatch = dispatch, .end = end, .destroy = destroy };
    w->display = display; w->origin = origin;
    w->queue = wl_display_create_queue(display);
    struct wl_display *wrapper = wl_proxy_create_wrapper(display);
    if (!w->queue || !wrapper) {
        if (wrapper) wl_proxy_wrapper_destroy(wrapper);
        if (w->queue) wl_event_queue_destroy(w->queue);
        free(w);
        return NULL;
    }
    wl_proxy_set_queue((struct wl_proxy *)wrapper, w->queue);
    w->registry = wl_display_get_registry(wrapper);
    wl_proxy_wrapper_destroy(wrapper);
    wl_registry_add_listener(w->registry, &globals, w);
    wl_display_roundtrip_queue(display, w->queue);
    wl_display_roundtrip_queue(display, w->queue);
    return w;
}
