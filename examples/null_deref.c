#include <stdio.h>

/* Reads through a null pointer between main and the final printf. The kernel
 * answers with SIGSEGV, and Chronos does not record signal delivery, so
 * recording this program must be rejected at the faulting instruction. */

int main(void) {
    int *volatile nowhere = NULL;
    int value = *nowhere;
    printf("value = %d\n", value);
    return 0;
}
