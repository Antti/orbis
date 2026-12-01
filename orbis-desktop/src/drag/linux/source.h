#pragma once
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

struct source {
    bool (*begin)(struct source *);
    void (*dispatch)(struct source *);
    void (*end)(struct source *);
    void (*destroy)(struct source *);
    bool active, requested;
    char *uri;
};
