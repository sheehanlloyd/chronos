#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

/* Creates a child process between main and the final printf. Chronos supports
 * single-process targets only, so recording this program must be rejected at
 * the fork. */

int main(void) {
    pid_t pid = fork();
    if (pid == 0) {
        _exit(0);
    }
    int status = 0;
    waitpid(pid, &status, 0);
    printf("child status = %d\n", status);
    return 0;
}
