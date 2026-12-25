#include <unistd.h>

/* Exits with a known status straight from main, so a recording made to exit
 * is short and ends at a terminal point with exit status 7. */

int main(void) {
    volatile int base = 3;
    int code = base + 4;
    _exit(code);
}
