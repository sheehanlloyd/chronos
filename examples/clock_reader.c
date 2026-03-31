#include <stdio.h>
#include <time.h>

int main(void) {
    for (int i = 0; i < 10; i++) {
        struct timespec ts;
        clock_gettime(CLOCK_MONOTONIC, &ts);
        printf("tick %d: %lld.%09ld\n", i, (long long)ts.tv_sec, ts.tv_nsec);
    }
    return 0;
}
