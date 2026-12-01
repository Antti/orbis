// Xdnd source on a private connection so winit keeps receiving its own events.
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include <X11/Xlib.h>
#include <X11/keysym.h>
#include <X11/cursorfont.h>
#include <xcb/xcb.h>
#include <time.h>
#include <stdint.h>

enum atom { AWARE, PROXY, ENTER, POSITION, STATUS, LEAVE, DROP, FINISHED, SELECTION, COPY, URI, TARGETS, COUNT };
static const char *const names[COUNT] = { "XdndAware", "XdndProxy", "XdndEnter", "XdndPosition",
    "XdndStatus", "XdndLeave", "XdndDrop", "XdndFinished", "XdndSelection", "XdndActionCopy",
    "text/uri-list", "TARGETS" };
struct x11 {
    bool active, requested, finished;
    char *uri;
    Display *display;
    xcb_connection_t *c;
    xcb_window_t root, origin, source, target, proxy;
    xcb_atom_t a[COUNT];
    xcb_cursor_t allowed, denied;
    uint8_t escape, version;
    bool grabbed, accepted, dropped, awaiting_status, position_pending, delivered;
    xcb_timestamp_t released, last_time;
    uint32_t last_xy;
    time_t deadline;
    xcb_selection_request_event_t waiting[16];
    size_t count;
};
static const uint16_t pointer_mask = XCB_EVENT_MASK_POINTER_MOTION | XCB_EVENT_MASK_BUTTON_RELEASE;

static uint32_t property(struct x11 *x, xcb_window_t w, enum atom a, xcb_atom_t type) {
    xcb_get_property_reply_t *r = xcb_get_property_reply(x->c,
        xcb_get_property(x->c, 0, w, x->a[a], type, 0, 1), NULL);
    uint32_t value = 0;
    if (r && r->format == 32 && r->value_len) memcpy(&value, xcb_get_property_value(r), 4);
    free(r);
    return value;
}
static void message(struct x11 *x, enum atom type, uint32_t b, uint32_t c, uint32_t d, uint32_t e) {
    if (!x->target) return;
    xcb_client_message_event_t m = { .response_type = XCB_CLIENT_MESSAGE, .format = 32,
        .window = x->target, .type = x->a[type], .data.data32 = {x->source, b, c, d, e} };
    xcb_send_event(x->c, 0, x->proxy, 0, (const char *)&m);
}
static void cursor(struct x11 *x, bool accepted) {
    xcb_change_active_pointer_grab(x->c, accepted ? x->allowed : x->denied, XCB_CURRENT_TIME, pointer_mask);
}
// XdndStatus has no sequence number. Keep at most one position in flight per
// target so a prior acceptance cannot authorize a drop at a different position.
static void send_position(struct x11 *x) {
    x->accepted = false;
    if (!x->target) return;
    if (x->awaiting_status) {
        x->position_pending = true;
        return;
    }
    x->position_pending = false;
    x->awaiting_status = true;
    message(x, POSITION, 0, x->last_xy, x->last_time, x->a[COPY]);
}
static void position(struct x11 *x, int16_t root_x, int16_t root_y, xcb_timestamp_t time) {
    xcb_window_t dest = 0, proxy = 0, window = x->root;
    uint32_t version = 0;
    while (window) {
        if (window == x->origin) { dest = 0; break; }
        xcb_window_t candidate = property(x, window, PROXY, XCB_ATOM_WINDOW);
        if (!candidate || property(x, candidate, PROXY, XCB_ATOM_WINDOW) != candidate) candidate = window;
        uint32_t v = property(x, candidate, AWARE, XCB_ATOM_ATOM);
        if (v >= 3) { dest = window; proxy = candidate; version = v < 5 ? v : 5; }
        xcb_translate_coordinates_reply_t *p = xcb_translate_coordinates_reply(x->c,
            xcb_translate_coordinates(x->c, x->root, window, root_x, root_y), NULL);
        if (!p) break;
        window = p->child;
        free(p);
    }
    if (x->target != dest) {
        message(x, LEAVE, 0, 0, 0, 0);
        x->target = dest; x->proxy = proxy; x->version = version;
        x->awaiting_status = x->position_pending = false;
        cursor(x, false);
        message(x, ENTER, version << 24, x->a[URI], 0, 0);
    }
    x->last_xy = ((uint32_t)(uint16_t)root_x << 16) | (uint16_t)root_y;
    x->last_time = time;
    send_position(x);
}
static void notify(struct x11 *x, const xcb_selection_request_event_t *request, xcb_atom_t prop) {
    // SendEvent always reads 32 bytes, including the protocol padding.
    union { xcb_selection_notify_event_t event; char bytes[32]; } wire = {0};
    wire.event = (xcb_selection_notify_event_t){ .response_type = XCB_SELECTION_NOTIFY,
        .time = request->time, .requestor = request->requestor, .selection = request->selection,
        .target = request->target, .property = prop };
    xcb_send_event(x->c, 0, request->requestor, 0, wire.bytes);
}
static void reply(struct x11 *x, const xcb_selection_request_event_t *r) {
    xcb_atom_t prop = r->property ? r->property : r->target;
    if (r->selection != x->a[SELECTION]) prop = 0;
    else if (r->target == x->a[TARGETS]) {
        xcb_atom_t types[] = {x->a[TARGETS], x->a[URI]};
        xcb_change_property(x->c, XCB_PROP_MODE_REPLACE, r->requestor, prop, XCB_ATOM_ATOM, 32, 2, types);
    } else if (r->target == x->a[URI] && x->uri) {
        xcb_change_property(x->c, XCB_PROP_MODE_REPLACE, r->requestor, prop, r->target, 8,
            (uint32_t)strlen(x->uri), x->uri);
        x->delivered = true;
    } else if (r->target == x->a[URI] && x->count < sizeof(x->waiting)/sizeof(*x->waiting)) {
        x->waiting[x->count++] = *r;
        x->requested = true;
        return;
    } else prop = 0;
    notify(x, r, prop);
}
static void ungrab(struct x11 *x) {
    if (x->grabbed) {
        xcb_ungrab_pointer(x->c, XCB_CURRENT_TIME);
        xcb_ungrab_keyboard(x->c, XCB_CURRENT_TIME);
        x->grabbed = false;
    }
}
static void end(struct x11 *x) {
    if (!x->dropped) message(x, LEAVE, 0, 0, 0, 0);
    ungrab(x);
    while (x->count) notify(x, &x->waiting[--x->count], XCB_NONE);
    // Destroying the owner releases this selection without clearing a newer owner's selection.
    if (x->source) xcb_destroy_window(x->c, x->source);
    x->source = x->target = 0;
    x->accepted = x->dropped = x->delivered = false;
    x->awaiting_status = x->position_pending = false;
    x->released = 0;
    xcb_flush(x->c);
}
static bool begin(struct x11 *x) {
    // Release the implicit button grab on the original (winit) connection before
    // claiming the pointer on the connection that processes Xdnd events.
    XUngrabPointer(x->display, CurrentTime);
    XSync(x->display, False);
    xcb_grab_pointer_reply_t *grab = xcb_grab_pointer_reply(x->c, xcb_grab_pointer(x->c, 0,
        x->root, pointer_mask, XCB_GRAB_MODE_ASYNC, XCB_GRAB_MODE_ASYNC, 0, x->denied, XCB_CURRENT_TIME), NULL);
    bool ok = grab && grab->status == XCB_GRAB_STATUS_SUCCESS;
    free(grab);
    if (!ok) return false;
    x->grabbed = true;
    xcb_query_pointer_reply_t *p = xcb_query_pointer_reply(x->c, xcb_query_pointer(x->c, x->root), NULL);
    bool held = p && (p->mask & XCB_BUTTON_MASK_1);
    int16_t root_x = p ? p->root_x : 0, root_y = p ? p->root_y : 0;
    free(p);
    if (!held) { end(x); return false; }
    xcb_grab_keyboard_reply_t *keyboard = xcb_grab_keyboard_reply(x->c,
        xcb_grab_keyboard(x->c, 0, x->root, XCB_CURRENT_TIME, XCB_GRAB_MODE_ASYNC, XCB_GRAB_MODE_ASYNC), NULL);
    free(keyboard);
    x->source = xcb_generate_id(x->c);
    xcb_create_window(x->c, 0, x->source, x->root, 0, 0, 1, 1, 0,
        XCB_WINDOW_CLASS_INPUT_ONLY, 0, 0, NULL);
    xcb_set_selection_owner(x->c, x->source, x->a[SELECTION], XCB_CURRENT_TIME);
    position(x, root_x, root_y, XCB_CURRENT_TIME);
    xcb_flush(x->c);
    return true;
}
static void dispatch(struct x11 *x) {
    xcb_generic_event_t *event;
    xcb_motion_notify_event_t motion = {0};
    while ((event = xcb_poll_for_event(x->c))) {
        switch (event->response_type & 127) {
        case XCB_MOTION_NOTIFY:
            if (x->grabbed) motion = *(xcb_motion_notify_event_t *)event;
            break;
        case XCB_KEY_PRESS:
            if (x->grabbed && ((xcb_key_press_event_t *)event)->detail == x->escape) x->active = false;
            break;
        case XCB_BUTTON_RELEASE: {
            xcb_button_release_event_t *b = (void *)event;
            if (!x->grabbed || b->detail != 1) break;
            motion.time = 0;
            position(x, b->root_x, b->root_y, b->time);
            ungrab(x);
            if (!x->target) { x->active = false; break; }
            x->released = b->time;
            // A file manager may initially reject the drag while it inspects the URI.
            // Remember where the user released the button while that request is pending.
            x->deadline = time(NULL) + 2;
            break;
        }
        case XCB_CLIENT_MESSAGE: {
            xcb_client_message_event_t *m = (void *)event;
            if (m->window != x->source || m->data.data32[0] != x->target) break;
            if (m->type == x->a[STATUS] && x->awaiting_status) {
                x->awaiting_status = false;
                if (x->position_pending) { send_position(x); break; }
                x->accepted = (m->data.data32[1] & 1) && m->data.data32[4] == x->a[COPY];
                if (x->grabbed) cursor(x, x->accepted);
            } else if (m->type == x->a[FINISHED] && x->dropped) {
                x->finished = x->delivered && (x->version < 5 ||
                    ((m->data.data32[1] & 1) && m->data.data32[2] == x->a[COPY]));
                x->active = false;
            }
            break;
        }
        case XCB_SELECTION_REQUEST:
            if (x->active) reply(x, (void *)event);
            break;
        case XCB_SELECTION_CLEAR:
            if (((xcb_selection_clear_event_t *)event)->owner == x->source) x->active = false;
            break;
        }
        free(event);
    }
    if (motion.time && x->grabbed && x->active) position(x, motion.root_x, motion.root_y, motion.time);
    if (x->active && x->uri && x->count) {
        while (x->count) reply(x, &x->waiting[--x->count]);
        // GTK reevaluates the target on a position event after reading the file list.
        // This also works when the pointer remains still for the whole extraction.
        if (!x->dropped) send_position(x);
        x->deadline = time(NULL) + (x->dropped ? 30 : 2);
    }
    if (x->active && x->released && x->accepted && !x->dropped) {
        message(x, DROP, 0, x->released, 0, 0);
        x->dropped = true;
        x->deadline = time(NULL) + 30;
    }
    if (x->active && x->released && !x->count && time(NULL) >= x->deadline) {
        // Some receivers copy asynchronously and omit Finished after accepting Drop.
        x->finished = x->dropped && x->delivered;
        x->active = false;
    }
    if (xcb_connection_has_error(x->c)) x->active = false;
    if (!x->active && x->source) end(x);
    xcb_flush(x->c);
}
void orbis_x11_cancel(struct x11 *x) {
    end(x);
    free(x->uri);
    x->uri = NULL;
    x->active = x->requested = x->finished = false;
}
bool orbis_x11_begin(struct x11 *x) {
    if (x->active) return false;
    orbis_x11_cancel(x);
    x->active = begin(x);
    return x->active;
}
int orbis_x11_poll(struct x11 *x) {
    if (x->active) dispatch(x);
    if (!x->active) return x->finished ? 3 : 0;
    return x->requested ? 2 : 1;
}
void orbis_x11_supply(struct x11 *x, const char *uri) {
    free(x->uri);
    x->uri = strdup(uri);
    if (!x->uri) orbis_x11_cancel(x);
}
void orbis_x11_destroy(struct x11 *x) {
    orbis_x11_cancel(x);
    XFreeCursor(x->display, x->allowed);
    XFreeCursor(x->display, x->denied);
    xcb_disconnect(x->c);
    free(x);
}
void *orbis_attach_x11(Display *display, unsigned long origin) {
    struct x11 *x = calloc(1, sizeof(*x));
    if (!x) return NULL;
    x->display = display; x->origin = (xcb_window_t)origin;
    int screen = 0;
    x->c = xcb_connect(DisplayString(display), &screen);
    if (xcb_connection_has_error(x->c)) { xcb_disconnect(x->c); free(x); return NULL; }
    xcb_screen_iterator_t it = xcb_setup_roots_iterator(xcb_get_setup(x->c));
    while (screen-- && it.rem) xcb_screen_next(&it);
    x->root = it.data->root;
    for (int i = 0; i < COUNT; i++) {
        xcb_intern_atom_reply_t *r = xcb_intern_atom_reply(x->c,
            xcb_intern_atom(x->c, 0, (uint16_t)strlen(names[i]), names[i]), NULL);
        if (!r) { xcb_disconnect(x->c); free(x); return NULL; }
        x->a[i] = r->atom;
        free(r);
    }
    x->allowed = (xcb_cursor_t)XCreateFontCursor(display, XC_hand2);
    x->denied = (xcb_cursor_t)XCreateFontCursor(display, XC_X_cursor);
    x->escape = XKeysymToKeycode(display, XK_Escape);
    return x;
}
