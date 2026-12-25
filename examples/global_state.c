#include <stdio.h>

/* File-scope state, changed in main before the final printf, for checking
 * that the debugger reads globals as well as locals. */

long shared_total = 5;
static int file_counter = 1;

int main(void) {
    int step = 2;
    shared_total += step;
    file_counter += 3;
    printf("shared_total = %ld file_counter = %d\n", shared_total, file_counter);
    return 0;
}
