#include <stdio.h>
#include <unistd.h>

/* Replaces its image with a second copy of itself between main and the final
 * printf. Chronos cannot follow a target into a new program image, so
 * recording this program must be rejected at the exec. */

int main(int argc, char **argv) {
    if (argc == 1) {
        execl("/proc/self/exe", argv[0], "again", (char *)NULL);
    }
    printf("argc = %d\n", argc);
    return 0;
}
