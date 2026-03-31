#include <stdio.h>

static int recurse(int n) {
    int local = n * 2;

    if (n == 0) {
        return local;
    }

    return local + recurse(n - 1);
}

int main(void) {
    int result = recurse(5);
    printf("result = %d\n", result);
    return 0;
}
