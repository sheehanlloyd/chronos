#include <stdio.h>

int main(void) {
    long counter = 0;

    for (int i = 0; i < 100; i++) {
        counter += i;
    }

    printf("counter = %ld\n", counter);
    return 0;
}
