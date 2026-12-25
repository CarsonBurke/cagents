// What a listening socket and a lock do when the process that made them ends
// and another goes on with them.
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#ifdef __APPLE__
#include <sys/event.h>
#endif
static char path[90], lockpath[90];
static double now(void){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return t.tv_sec*1e3+t.tv_nsec/1e6;}
static int peer(int fd){
#ifdef __APPLE__
  pid_t p=-1;socklen_t n=sizeof p;if(getsockopt(fd,SOL_LOCAL,LOCAL_PEERPID,&p,&n))return -errno;return p;
#else
  struct {int pid;unsigned uid,gid;} c;socklen_t n=sizeof c;if(getsockopt(fd,SOL_SOCKET,SO_PEERCRED,&c,&n))return -errno;return c.pid;
#endif
}
static int dial(int nonblock){int s=socket(AF_UNIX,SOCK_STREAM,0);struct sockaddr_un a={.sun_family=AF_UNIX};strcpy(a.sun_path,path);
  if(nonblock)fcntl(s,F_SETFL,O_NONBLOCK);if(connect(s,(void*)&a,sizeof a)){int e=errno;close(s);errno=e;return -1;}return s;}
static void give(int ch,int *fds){char b='x';struct iovec v={&b,1};char c[CMSG_SPACE(8)];memset(c,0,sizeof c);struct msghdr m={.msg_iov=&v,.msg_iovlen=1,.msg_control=c,.msg_controllen=sizeof c};
  struct cmsghdr*h=CMSG_FIRSTHDR(&m);h->cmsg_level=SOL_SOCKET;h->cmsg_type=SCM_RIGHTS;h->cmsg_len=CMSG_LEN(8);memcpy(CMSG_DATA(h),fds,8);if(sendmsg(ch,&m,0)!=1)perror("sendmsg");}
static void take(int ch,int *fds){char b;struct iovec v={&b,1};char c[CMSG_SPACE(8)];struct msghdr m={.msg_iov=&v,.msg_iovlen=1,.msg_control=c,.msg_controllen=sizeof c};
  if(recvmsg(ch,&m,0)!=1){perror("recvmsg");exit(3);}memcpy(fds,CMSG_DATA(CMSG_FIRSTHDR(&m)),8);}
static void serve(int l,const char*who,int delay){for(;;){int c=accept(l,0,0);if(c<0){if(errno==EAGAIN){usleep(1000);continue;}perror("accept");exit(4);}usleep(delay);dprintf(c,"%s %d\n",who,getpid());char b[9];while(read(c,b,9)>0);close(c);}}
static void greet(int s,const char*when){char b[64]={0};struct pollfd p={s,POLLIN,0};int r=poll(&p,1,3000);if(r==1){int n=read(s,b,63);if(n<=0){printf("%s: ended without a greeting (%s)\n",when,n?strerror(errno):"end of file");return;}b[strcspn(b,"\n")]=0;printf("%s: greeted by \"%s\", peer now %d\n",when,b,peer(s));}else printf("%s: no greeting\n",when);}
static int lock_free(void){int f=open(lockpath,O_RDWR);int r=flock(f,LOCK_EX|LOCK_NB);int e=errno;close(f);return r==0?1:(e==EWOULDBLOCK?0:-e);}
int main(void){setvbuf(stdout,0,_IONBF,0);signal(SIGPIPE,SIG_IGN);char d[]="/tmp/probe-XXXXXX";mkdtemp(d);sprintf(path,"%s/s",d);sprintf(lockpath,"%s/l",d);close(open(lockpath,O_CREAT|O_RDWR,0600));
  int ak[2],kp[2],go[2];socketpair(AF_UNIX,SOCK_STREAM,0,ak);socketpair(AF_UNIX,SOCK_STREAM,0,kp);pipe(go);
  printf("this process %d\n",getpid());
  pid_t a=fork();if(!a){int l=socket(AF_UNIX,SOCK_STREAM,0);struct sockaddr_un n={.sun_family=AF_UNIX};strcpy(n.sun_path,path);bind(l,(void*)&n,sizeof n);listen(l,SOMAXCONN);
    int f=open(lockpath,O_RDWR);flock(f,LOCK_EX);int fds[2]={l,f};give(ak[0],fds);serve(l,"A",50000);}
  pid_t k=fork();if(!k){int fds[2];take(ak[1],fds);dprintf(kp[0],"K");char b;read(go[0],&b,1);
    int kb[2];socketpair(AF_UNIX,SOCK_STREAM,0,kb);pid_t bpid=fork();if(!bpid){close(fds[0]);close(fds[1]);int g[2];take(kb[1],g);read(go[0],&b,1);int r=listen(g[0],SOMAXCONN);printf("B listens again: %s\n",r?strerror(errno):"ok");
      fcntl(g[0],F_SETFL,O_NONBLOCK);serve(g[0],"B",50000);}
    give(kb[0],fds);dprintf(kp[0],"%d ",bpid);for(;;)pause();}
  char b[32]={0};read(kp[1],b,1);printf("A %d, K %d\n",a,k);
  int c=dial(0);printf("connected to A: peer at once %d\n",peer(c));greet(c,"A's client");
  kill(a,SIGKILL);waitpid(a,0,0);usleep(20000);printf("A killed: its client's peer %d, lock free %d\n",peer(c),lock_free());
  char x;int r=read(c,&x,1);printf("A's client reads %d\n",r);
  double t=now();int w=dial(0);printf("connect while nobody accepts: %s after %.1f ms, peer %d\n",w<0?strerror(errno):"ok",now()-t,w<0?0:peer(w));
  if(w>=0){r=write(w,"q",1);printf("write while nobody accepts: %d\n",r);}
  write(go[1],"1",1);int n=0;while(n<31&&read(kp[1],b+n,1)==1&&b[n]!=' ')n++;pid_t bp=atoi(b);printf("B %d has both; waiting client's peer %d\n",bp,w<0?0:peer(w));
  write(go[1],"2",1);usleep(20000);printf("after B listens again: waiting client's peer %d\n",w<0?0:peer(w));
  int v=dial(0);printf("a new client: peer at once %d\n",peer(v));
  if(w>=0){greet(w,"the client that waited");close(w);}
  greet(v,"the new client");
#ifdef __APPLE__
  int q=kqueue();struct kevent e;EV_SET(&e,bp,EVFILT_PROC,EV_ADD,NOTE_EXIT,0,0);printf("watch a grandchild: %s\n",kevent(q,&e,1,0,0,0)?strerror(errno):"ok");
  kill(bp,SIGKILL);t=now();struct pollfd p={q,POLLIN,0};r=poll(&p,1,3000);printf("poll on kqueue after its end: %d (%x) after %.1f ms\n",r,p.revents,now()-t);
#else
  kill(bp,SIGKILL);usleep(50000);
#endif
  printf("B killed: lock free %d\n",lock_free());
  int count=0;while(count<5000&&dial(1)>=0)count++;printf("%d connects fit while nobody accepts, then %s\n",count,strerror(errno));
  kill(k,SIGKILL);waitpid(k,0,0);usleep(50000);printf("K killed: lock free %d\n",lock_free());int z=dial(0);printf("connect: %s\n",z<0?strerror(errno):"ok");
  unlink(path);unlink(lockpath);rmdir(d);return 0;}
