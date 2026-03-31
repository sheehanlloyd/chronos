#include <stdio.h>
#include <stdlib.h>
#include <string.h>

struct payload {
    int value;
    char tag[16];
};

int main(void) {
    struct payload *p = malloc(sizeof(struct payload));
    if (!p) {
        return 1;
    }

    p->value = 42;
    strcpy(p->tag, "original");

    free(p);

    /* use-after-free: corrupts the freed allocation */
    p->value = 1337;
    strcpy(p->tag, "corrupted");

    printf("value = %d tag = %s\n", p->value, p->tag);
    return 0;
}
