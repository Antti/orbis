#include "source.h"

void orbis_linux_cancel(struct source *s) {
    s->end(s);
    free(s->uri);
    s->uri = NULL;
    s->active = s->requested = false;
}
bool orbis_linux_begin(struct source *s) {
    if (s->active) return false;
    orbis_linux_cancel(s);
    s->active = s->begin(s);
    return s->active;
}
int orbis_linux_poll(struct source *s) {
    s->dispatch(s);
    if (!s->active) return 0;
    return s->requested ? 2 : 1;
}
void orbis_linux_supply(struct source *s, const char *uri) {
    free(s->uri);
    s->uri = strdup(uri);
    if (!s->uri) orbis_linux_cancel(s);
}
void orbis_linux_destroy(struct source *s) {
    orbis_linux_cancel(s);
    s->destroy(s);
}
