// Round trip between 2 processes (Linux x86-64): pipe, shared memory with a futex, shared memory spinning.
// gcc -O2 -o ipc ipc.c && ./ipc
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <stdatomic.h>
#include <unistd.h>
#include <time.h>
#include <signal.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <sys/syscall.h>
#include <linux/futex.h>
#define MAX (1<<20)
typedef struct { _Alignas(64) _Atomic uint32_t req; _Alignas(64) _Atomic uint32_t rsp; _Alignas(64) char a[MAX]; char b[MAX]; } shm_t;
static double now(){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return t.tv_sec*1e6+t.tv_nsec/1e3;}
static void fw(_Atomic uint32_t*p,uint32_t v){syscall(SYS_futex,p,FUTEX_WAIT,v,0,0,0);}
static void fk(_Atomic uint32_t*p){syscall(SYS_futex,p,FUTEX_WAKE,1,0,0,0);}
static void waitv(_Atomic uint32_t*p,uint32_t want,int spin){uint32_t v;while((v=atomic_load_explicit(p,memory_order_acquire))!=want){if(spin)__builtin_ia32_pause();else fw(p,v);}}
static int cmp(const void*x,const void*y){double a=*(double*)x,b=*(double*)y;return a<b?-1:a>b;}
static void full(int fd,char*b,size_t n,int w){while(n){ssize_t k=w?write(fd,b,n):read(fd,b,n);if(k<=0)_exit(0);b+=k;n-=k;}}
int main(){
  size_t sizes[]={100,10000,1000000}; const char*names[]={"pipe","shm+futex","shm+spin"};
  static double s[400000]; char*loc=malloc(MAX);memset(loc,1,MAX);
  for(int r=0;r<3;r++)for(int m=0;m<3;m++)for(int z=0;z<3;z++){
    size_t n=sizes[z]; shm_t*h=mmap(0,sizeof*h,PROT_READ|PROT_WRITE,MAP_SHARED|MAP_ANONYMOUS,-1,0); memset(h,0,sizeof*h);
    int p1[2],p2[2]; pipe(p1);pipe(p2);
    pid_t c=fork();
    if(!c){char*l=malloc(MAX);memset(l,1,MAX);close(p1[1]);close(p2[0]);
      for(uint32_t i=1;;i++){ if(m==0){full(p1[0],l,n,0);full(p2[1],l,n,1);}
        else{waitv(&h->req,i,m==2);memcpy(l,h->a,n);memcpy(h->b,l,n);atomic_store_explicit(&h->rsp,i,memory_order_release);if(m==1)fk(&h->rsp);} } }
    close(p1[0]);close(p2[1]);
    double t0=now();int k=0;
    for(uint32_t i=1;now()-t0<500000&&k<400000;i++){double b=now();
      if(m==0){full(p1[1],loc,n,1);full(p2[0],loc,n,0);}
      else{memcpy(h->a,loc,n);atomic_store_explicit(&h->req,i,memory_order_release);if(m==1)fk(&h->req);waitv(&h->rsp,i,m==2);memcpy(loc,h->b,n);}
      s[k++]=now()-b;}
    kill(c,SIGKILL);waitpid(c,0,0);close(p1[1]);close(p2[0]);munmap(h,sizeof*h);
    qsort(s,k,sizeof*s,cmp); printf("%d %-10s %8zu B p50=%.2f us p99=%.2f us\n",r,names[m],n,s[k/2],s[(int)(k*.99)]);
  }}
