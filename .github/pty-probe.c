#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <assert.h>

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static atomic_int live, errors, peak;
static int serialized;
static void *probe(void *unused) {
    int a[20], b[20];
    for (int n = 0; n < 500; ++n) {
        for (int i = 0; i < 20; ++i) {
            if (serialized) pthread_mutex_lock(&lock);
            const char *stage = "posix_openpt";
            a[i] = posix_openpt(O_RDWR|O_NOCTTY);
            if (a[i] < 0) goto failed;
            int count = ++live, max = peak;
            while (count > max && !atomic_compare_exchange_weak(&peak, &max, count)) {}
            stage = "grantpt";
            if (grantpt(a[i])) goto failed;
            stage = "unlockpt";
            if (unlockpt(a[i])) goto failed;
            stage = "ptsname";
            char *name = ptsname(a[i]);
            if (!name) goto failed;
            stage = "open replica";
            b[i] = open(name, O_RDWR|O_NOCTTY);
            if (b[i] < 0) goto failed;
            if (serialized) pthread_mutex_unlock(&lock);
            continue;
        failed:
            if (++errors <= 25) fprintf(stderr, "stage=%s errno=%d live=%d round=%d lock=%d\n", stage, errno, live, n, serialized);
            if (a[i] >= 0) { close(a[i]); --live; a[i] = -1; }
            if (serialized) pthread_mutex_unlock(&lock);
        }
        for (int i = 0; i < 20; ++i) {
            if (a[i] < 0) continue;
            close(b[i]); close(a[i]); --live;
        }
    }
    return NULL;
}
int main(void) {
    for (serialized = 0; serialized <= 1; ++serialized) {
        pthread_t p[4];
        peak = errors = 0;
        for (int i = 0; i < 4; ++i) assert(!pthread_create(&p[i], NULL, probe, NULL));
        for (int i = 0; i < 4; ++i) assert(!pthread_join(p[i], NULL));
        printf("attempts=40000 lock=%d failures=%d peak=%d live=%d\n", serialized, errors, peak, live);
    }
}
