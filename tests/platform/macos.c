#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static void check(int ok, const char *operation) {
    if (!ok) {
        perror(operation);
        exit(1);
    }
}

int main(int argc, char **argv) {
    if (argc != 2) return 1;
    pid_t descendant = fork();
    check(descendant >= 0, "fork");
    alarm(30);

    char byte;
    int input = open("input", O_RDONLY);
    check(input >= 0 && read(input, &byte, 1) == 1 && byte == 'x', "read input");
    close(input);
    int denied = open("input", O_WRONLY);
    check(denied == -1 && (errno == EPERM || errno == EACCES), "expected write denial");

    struct sockaddr_un address = {.sun_family = AF_UNIX};
    check(strlen(argv[1]) < sizeof(address.sun_path), "socket path too long");
    strcpy(address.sun_path, argv[1]);
    int client = socket(AF_UNIX, SOCK_STREAM, 0);
    check(client >= 0 && connect(client, (struct sockaddr *)&address, sizeof(address)) == 0,
          "connect to oracle");
    check(read(client, &byte, 1) == 1 && byte == 'Q', "oracle challenge");
    int output = open(descendant ? "out/child" : "out/descendant", O_CREAT | O_EXCL | O_WRONLY, 0600);
    check(output >= 0 && write(output, "ok", 2) == 2 && close(output) == 0, "write output");
    check(dprintf(client, "A %d\n", getpid()) > 0, "reply to oracle");
    close(client);
    for (;;) pause();
}
