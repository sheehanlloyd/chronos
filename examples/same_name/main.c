#include <stdio.h>

/* Two source files in this program are both called part.c (in different
 * directories), so the bare name "part.c" is ambiguous. */

int left_part(int x);
int right_part(int x);

int main(void) {
    int total = left_part(1) + right_part(2);
    printf("total = %d\n", total);
    return 0;
}
