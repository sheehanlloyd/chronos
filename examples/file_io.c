#include <stdio.h>
#include <string.h>

int main(void) {
    FILE *f = fopen("file_io_data.txt", "w");
    if (!f) {
        perror("fopen write");
        return 1;
    }

    for (int i = 0; i < 10; i++) {
        fprintf(f, "line %d\n", i);
    }
    fclose(f);

    f = fopen("file_io_data.txt", "r");
    if (!f) {
        perror("fopen read");
        return 1;
    }

    char buf[64];
    long total = 0;

    /* buffered reads at advancing offsets */
    while (fgets(buf, sizeof(buf), f)) {
        total += (long)strlen(buf);
    }
    fclose(f);

    printf("total bytes read = %ld\n", total);
    return 0;
}
