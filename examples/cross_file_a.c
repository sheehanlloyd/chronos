#include <stdio.h>

int cross_callee(int x);

int main(void) {
    int r = 0;
    r = cross_callee(5); /* line 7: the callee's whole body is line 7 of the other file */
    printf("r = %d\n", r);
    return 0;
}
