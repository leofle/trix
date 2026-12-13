#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <assert.h>
#include <sys/mman.h>
#include <sys/wait.h>
#ifdef __APPLE__
#include <util.h>
#else
#include <pty.h>
#endif

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static struct stats { atomic_int live, errors, peak, retries, recovered, neg, negok, second; } *s;
static int base, last;
static char mode;
static int allocate(int *a, int *b, int split, const char **stage) {
    *stage = "openpty";
    if (!split) return openpty(a,b,NULL,NULL,NULL);
    *stage = "posix_openpt";
    if ((*a = posix_openpt(O_RDWR|O_NOCTTY)) < 0) return -1;
    char path[128];
    *stage = "grantpt"; if (grantpt(*a)) goto fail;
    *stage = "unlockpt"; if (unlockpt(*a)) goto fail;
    *stage = "ptsname_r"; if (ptsname_r(*a,path,sizeof(path))) goto fail;
    *stage = "open replica"; if ((*b = open(path,O_RDWR|O_NOCTTY)) >= 0) return 0;
fail: {
    int saved = errno; close(*a); errno = saved; return -1;
}}
static int attempt(int *a,int *b,int split,const char **stage,int *first) {
    int result=allocate(a,b,split,stage);
    *first = result ? errno : 0;
    if (*first == -6) {
        ++s->neg;
        const char *retry_stage;
        result=allocate(a,b,split,&retry_stage);
        if (!result) ++s->negok;
    } else if (*first == ENXIO) {
        ++s->retries;
        const char *retry_stage;
        for(int i=1; i<3 && result; ++i) {
            result=allocate(a,b,split,&retry_stage);
            if(!result) {++s->recovered; if(i==1) ++s->second;}
            else if(errno!=ENXIO) break;
        }
    }
    return result;
}
static void *probe(void *unused) {
    int a[12], b[12];
    const char *stage;
    for (int n = 0; n < 500; ++n) {
        for (int i = 0; i < 12; ++i) {
            if ((mode=='B'||mode=='L')) pthread_mutex_lock(&lock);
            int e, count0=s->live;
            int result=attempt(&a[i],&b[i],mode=='C',&stage,&e);
            if(e) {
                ++s->errors;
                fprintf(stderr,"%c stage=%s errno=%d live=%d round=%d still_failed=%d\n",mode,stage,e,base+count0,n,result!=0);
            }
            if (result) {
                a[i] = -1;
            } else {
                int count = ++s->live, max = s->peak;
                while (count > max && !atomic_compare_exchange_weak(&s->peak,&max,count)) {}
            }
            if ((mode=='B'||mode=='L')) pthread_mutex_unlock(&lock);
        }
        for (int i = 0; i < 12; ++i) {
            if (a[i] < 0) continue;
            if(mode=='L') pthread_mutex_lock(&lock);
            close(b[i]); close(a[i]); --s->live;
            if(mode=='L') pthread_mutex_unlock(&lock);
        }
    }
    return NULL;
}
static void fill(int slots) {
    while (base < slots) {
        int a,b;
        assert(!openpty(&a,&b,NULL,NULL,NULL));
        ++base; last=b;
    }
}
static void race(int wait_first, int split) {
    int fd, a, b, err=0, recovered=0, plus=s->retries, minus=s->neg;
    const char *stage;
    for (int i=0; i<10; ++i) {
        pid_t p = forkpty(&fd,NULL,NULL,NULL);
        assert(p>=0);
        char c;
        if (!p) { alarm(3); for(int j=3;j<=last;++j) close(j); write(1,"x",1); read(0,&c,1); _exit(0); }
        assert(read(fd,&c,1)==1);
        close(fd);
        if (wait_first) assert(waitpid(p,NULL,0)==p);
        int e, result=attempt(&a,&b,split,&stage,&e);
        if (!wait_first) assert(waitpid(p,NULL,0)==p);
        if (e) {
            ++err;
            printf("race stage=%s errno=%d boundary=%d wait=%d trial=%d still_failed=%d\n",stage,e,base+1,wait_first,i,result!=0);
            if (!result) ++recovered;
        }
        if(!result) {close(b); close(a);}
    }
    printf("base=%d wait=%d split=%d attempts=10 failures=%d immediate_recovery=%d plus6=%d minus6=%d\n",base,wait_first,split,err,recovered,s->retries-plus,s->neg-minus);
}
int main(int argc,char **argv) {
    setbuf(stdout,NULL);
    alarm(180);
    int limit=atoi(argv[1]);
    s=mmap(NULL,sizeof(*s),PROT_READ|PROT_WRITE,MAP_SHARED|MAP_ANON,-1,0);
    assert(s!=MAP_FAILED);
    for (int step=0; step<5 && (step+1)*48<limit; ++step) {
        fill(step*48);
        pthread_t p[4];
        mode="DCABL"[step];
        s->peak=s->errors=s->retries=s->recovered=s->neg=s->negok=s->second=0;
        for(int i=0;i<4;++i) {
            if(mode=='D') { pid_t pid=fork(); assert(pid>=0); if(!pid){probe(NULL); _exit(0);} }
            else assert(!pthread_create(&p[i],NULL,probe,NULL));
        }
        for(int i=0;i<4;++i) {
            if(mode=='D') { int status; assert(wait(&status)>0 && !status); }
            else assert(!pthread_join(p[i],NULL));
        }
        printf("%c attempts=24000 failures=%d base=%d peak=%d live=%d plus6=%d recovered=%d second=%d minus6=%d negok=%d\n",mode,s->errors,base,base+s->peak,s->live,s->retries,s->recovered,s->second,s->neg,s->negok);
    }
    s->retries=s->recovered=s->neg=s->negok=s->second=0;
    for (int n=256; n<limit-2 && n<=480; n+=16) {
        fill(n-1);
        printf("step=%d held=%d last replica=%s\n",n,base,ttyname(last));
        for (int split=0;split<2;++split) race(1,split);
        for (int split=0;split<2;++split) race(0,split ^ ((n/16)%2));
    }
    printf("controlled plus6=%d recovered=%d second=%d minus6=%d negok=%d\n",s->retries,s->recovered,s->second,s->neg,s->negok);
}
