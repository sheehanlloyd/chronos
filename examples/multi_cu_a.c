#include <stdio.h>

int add_from_b(int a, int b);

int main(void) {
    int result = add_from_b(3, 4);
    printf("result = %d\n", result);
    return 0;
}
