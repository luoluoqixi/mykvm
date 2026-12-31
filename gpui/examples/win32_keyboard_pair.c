// Visible 3-minute Win32 experiment. Only plain physical Space in this
// test's foreground window can be blocked. Never forward or store text.
// cl /TC /std:c17 /utf-8 /W4 /WX /O2 /MT win32_keyboard_pair.c /link user32.lib /SUBSYSTEM:WINDOWS
#define UNICODE
#define _UNICODE
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdio.h>

enum { PRIMARY, SECOND, RAW, WINDOW, NCHANNEL };
enum { SINGLE, LOCAL, CHILD };
enum { CAP = 512, TAPS = 3, DEADLINE = 180000 };
typedef struct { int pair, block; } Phase;
static const Phase plan[] = {
    {SINGLE,0}, {LOCAL,0}, {LOCAL,1}, {CHILD,0}, {CHILD,1}, {SINGLE,0}
};
static const Phase resident[] = {
    {SINGLE,1}, {CHILD,0}, {CHILD,1}, {CHILD,1},
    {CHILD,0}, {CHILD,1}, {SINGLE,1}, {CHILD,1}
};
#define HALF ((int)ARRAYSIZE(plan))
#define TOTAL (2*HALF)
typedef struct { DWORD time; BOOL up; } Edge;
typedef struct {
    Edge edge[CAP];
    volatile LONG count, overflow, ups, injected;
} Channel;
typedef struct {
    HWND panel;
    BOOL sustained, resumeOnly;
    DWORD owner;
    ULONGLONG until;
    volatile LONG active, stage, stop, ready, failed, installed, removed, rawRemoved;
    volatile LONG blocked[TOTAL], errors[TOTAL];
    Channel data[TOTAL][NCHANNEL];
} Shared;
static Shared *s;
static int stages(void) { return s->resumeOnly ? 4 : s->sustained ? (int)ARRAYSIZE(resident) : TOTAL; }
static Phase phase(int g) { return s->sustained ? resident[g] : plan[g%HALF]; }
static int owner(int g) { return s->sustained ? 0 : g/HALF; }
static HANDLE mapping;
static HWND label;
static int group;
static unsigned loss;
static ULONGLONG began, settle;
static ULONGLONG armed, quietSince;
static BOOL complete, dry, waiting;
static LONG readLong(volatile LONG *p) { return InterlockedCompareExchange(p,0,0); }
static BOOL alive(void) {
    DWORD pid=0;
    return !readLong(&s->stop) && GetTickCount64()<s->until &&
        GetWindowThreadProcessId(s->panel,&pid) && pid==s->owner;
}
static int current(void) {
    LONG g=readLong(&s->stage);
    return g>=0 && g<stages() && readLong(&s->active) &&
        GetForegroundWindow()==s->panel && alive() ? (int)g : -1;
}
// A single writer per channel publishes a completed edge to the UI.
static void record(int g,int id,DWORD time,BOOL up) {
    Channel *c=&s->data[g][id];
    LONG n=readLong(&c->count);
    if (n>=CAP) { InterlockedIncrement(&c->overflow); return; }
    c->edge[n]=(Edge){time,up};
    InterlockedIncrement(&c->count);
    if (up) InterlockedIncrement(&c->ups);
}
static LRESULT observe(int id,int code,WPARAM w,LPARAM l) {
    if (code==HC_ACTION) {
        int g=current();
        if (g>=0) {
            const KBDLLHOOKSTRUCT *k=(const KBDLLHOOKSTRUCT *)l;
            if (k->vkCode==VK_SPACE) {
                if (k->flags & LLKHF_INJECTED) InterlockedIncrement(&s->data[g][id].injected);
                else if (w==WM_KEYDOWN || w==WM_KEYUP) {
                    record(g,id,k->time,w==WM_KEYUP);
                    if (id==PRIMARY && phase(g).block && current()==g &&
                        !((GetAsyncKeyState(VK_CONTROL)|GetAsyncKeyState(VK_SHIFT)|
                        GetAsyncKeyState(VK_LWIN)|GetAsyncKeyState(VK_RWIN)|
                        GetAsyncKeyState(VK_MENU)) & 0x8000)) {
                        InterlockedIncrement(&s->blocked[g]);
                        return 1;
                    }
                }
            }
        }
    }
    return CallNextHookEx(NULL,code,w,l);
}
static LRESULT CALLBACK primary(int c,WPARAM w,LPARAM l) { return observe(PRIMARY,c,w,l); }
static LRESULT CALLBACK secondary(int c,WPARAM w,LPARAM l) { return observe(SECOND,c,w,l); }
typedef struct {
    int id;
    HANDLE thread, ready;
    volatile LONG quit;
    DWORD tid;
} Worker;
static DWORD WINAPI pump(void *arg) {
    Worker *a=arg;
    MSG m;
    PeekMessageW(&m,NULL,0,0,PM_NOREMOVE);
    HHOOK hook=SetWindowsHookExW(WH_KEYBOARD_LL,a->id==PRIMARY ? primary : secondary,NULL,0);
    if (!hook) { InterlockedExchange(&s->failed,1); return 1; }
    InterlockedIncrement(&s->installed);
    SetEvent(a->ready);
    while (!readLong(&a->quit) && alive()) {
        while (PeekMessageW(&m,NULL,0,0,PM_REMOVE)) DispatchMessageW(&m);
        MsgWaitForMultipleObjects(0,NULL,FALSE,20,QS_ALLINPUT);
    }
    if (!UnhookWindowsHookEx(hook)) { InterlockedExchange(&s->failed,2); return 2; }
    InterlockedIncrement(&s->removed);
    return 0;
}
static BOOL install(Worker *a,int id) {
    a->id=id;
    InterlockedExchange(&a->quit,0);
    a->ready=CreateEventW(NULL,TRUE,FALSE,NULL);
    if (!a->ready) return FALSE;
    a->thread=CreateThread(NULL,0,pump,a,0,&a->tid);
    return a->thread && WaitForSingleObject(a->ready,1500)==WAIT_OBJECT_0;
}
static void removeWorker(Worker *a) {
    if (a->thread) {
        InterlockedExchange(&a->quit,1);
        PostThreadMessageW(a->tid,WM_NULL,0,0);
        if (WaitForSingleObject(a->thread,2000)!=WAIT_OBJECT_0) {
            InterlockedExchange(&s->failed,3);
            ExitProcess(3);
        }
        CloseHandle(a->thread);
        a->thread=NULL;
    }
    if (a->ready) { CloseHandle(a->ready); a->ready=NULL; }
}
static BOOL registerSink(HWND sink) {
    RAWINPUTDEVICE dev={1,6,sink ? RIDEV_INPUTSINK : RIDEV_REMOVE,sink};
    return RegisterRawInputDevices(&dev,1,sizeof dev);
}
static void rawInput(MSG *m) {
    int g=current();
    if (g>=0) {
        RAWINPUT input;
        UINT size=sizeof input;
        UINT n=GetRawInputData((HRAWINPUT)m->lParam,RID_INPUT,&input,&size,sizeof input.header);
        if (n==(UINT)-1 || n<sizeof input.header+sizeof(RAWKEYBOARD)) InterlockedIncrement(&s->errors[g]);
        else if (input.header.dwType==RIM_TYPEKEYBOARD && input.header.hDevice &&
                 input.data.keyboard.VKey==VK_SPACE)
            record(g,RAW,m->time,(input.data.keyboard.Flags & RI_KEY_BREAK)!=0);
    }
    DefWindowProcW(m->hwnd,m->message,m->wParam,m->lParam);
}
// Run the primary and raw monitor in the panel process for groups 1-6,
// and in a separate process for 7-12. A third participant only observes.
// Keep each pair continuously installed from pass through block.
static DWORD WINAPI host(void *arg) {
    int role=(int)(INT_PTR)arg; // 0 foreground, 1 background, 2 external observer
    Worker mainHook={0},aux={0};
    HWND sink=NULL;
    MSG m;
    BOOL registered=FALSE;
    int seen=-1;
    while (alive() && !readLong(&s->failed)) {
        int g=(int)readLong(&s->stage);
        if (g>=0 && g<stages() && g!=seen) {
            BOOL own=role==owner(g);
            BOOL second=phase(g).pair==(role==2 ? CHILD : LOCAL) && (own || role==2);
            if (!second && aux.thread) removeWorker(&aux);
            if (!own && mainHook.thread) {
                if (!registerSink(NULL)) break;
                InterlockedIncrement(&s->rawRemoved);
                registered=FALSE;
                DestroyWindow(sink);
                sink=NULL;
                removeWorker(&mainHook);
            }
            if (own && !mainHook.thread) {
                if (!install(&mainHook,PRIMARY)) break;
                sink=CreateWindowW(L"STATIC",NULL,0,0,0,0,0,HWND_MESSAGE,NULL,NULL,NULL);
                if (!sink || !registerSink(sink)) break;
                registered=TRUE;
            }
            if (second && !aux.thread && !install(&aux,SECOND)) break;
            seen=g;
            InterlockedOr(&s->ready,1L<<role);
        }
        while (PeekMessageW(&m,NULL,0,0,PM_REMOVE)) {
            if (m.message==WM_INPUT && m.hwnd==sink) rawInput(&m);
            else DispatchMessageW(&m);
        }
        MsgWaitForMultipleObjects(0,NULL,FALSE,10,QS_ALLINPUT);
    }
    if (alive() && !readLong(&s->failed)) InterlockedExchange(&s->failed,4);
    removeWorker(&aux);
    if (registered) {
        if (registerSink(NULL)) InterlockedIncrement(&s->rawRemoved);
        else InterlockedExchange(&s->failed,5);
    }
    if (sink) DestroyWindow(sink);
    removeWorker(&mainHook);
    return (DWORD)readLong(&s->failed);
}

static HANDLE tasks[3];
static HANDLE child(int role) {
    WCHAR path[MAX_PATH],cmd[512];
    STARTUPINFOW si={0};
    PROCESS_INFORMATION pi={0};
    si.cb=sizeof si;
    if (!GetModuleFileNameW(NULL,path,MAX_PATH)) return NULL;
    swprintf_s(cmd,512,L"\"%ls\" --participant %d %p",path,role,mapping);
    if (!CreateProcessW(path,cmd,NULL,NULL,TRUE,0,NULL,NULL,&si,&pi)) return NULL;
    CloseHandle(pi.hThread);
    return pi.hProcess;
}
static int participant(PWSTR args) {
    int role=0;
    if (swscanf_s(args,L"--participant %d %p",&role,&mapping)!=2 || (role!=1 && role!=2)) return 6;
    s=MapViewOfFile(mapping,FILE_MAP_ALL_ACCESS,0,0,sizeof *s);
    WCHAR name[64];
    if (!s || !alive() || !GetClassNameW(s->panel,name,64) ||
        lstrcmpW(name,L"MyKVMVisiblePairProbe")) return 7;
    return (int)host((void *)(INT_PTR)role);
}
static void report(const char *tag) {
    Channel *c=s->data[group];
    Phase p=phase(group);
    printf("%s group=%d host=%s pair=%s block=%d ms=%llu lost_focus=%u blocked=%ld errors=%ld installs=%ld removals=%ld",
        tag,group+1,owner(group)?"back":"front",p.pair==LOCAL?"local":p.pair==CHILD?"external":"single",
        p.block,GetTickCount64()-began,loss,s->blocked[group],s->errors[group],s->installed,s->removed);
    const char *names[]={"main","aux","raw","window"};
    int ref=p.block?SECOND:WINDOW;
    for (int j=0;j<NCHANNEL;++j) {
        LONG n=readLong(&c[j].count);
        int match=0,orderErrors=0;
        for (int k=0;k<n;++k) {
            Edge e=c[j].edge[k];
            if (e.up!=k%2) ++orderErrors;
            if (k<c[ref].count && e.up==c[ref].edge[k].up && e.time==c[ref].edge[k].time) ++match;
        }
        printf(" %s=%ld/%ld match=%d order_errors=%d overflow=%ld injected=%ld",names[j],
            n-c[j].ups,c[j].ups,match,orderErrors,c[j].overflow,c[j].injected);
    }
    printf(" armed_ms=%llu first_main_ms=%lu first_window_ms=%lu\n",armed ? armed-began : 0,
        c[PRIMARY].count ? c[PRIMARY].edge[0].time-(DWORD)began : 0,
        c[WINDOW].count ? c[WINDOW].edge[0].time-(DWORD)began : 0);
    fflush(stdout);
}
static void begin(void) {
    InterlockedExchange(&s->active,0);
    InterlockedExchange(&s->ready,0);
    InterlockedExchange(&s->stage,group);
    loss=0;
    began=GetTickCount64();
    quietSince=began;
    armed=0;
    settle=0;
    SetWindowTextW(label,L"准备中，请稍等…");
}
static void tick(HWND hwnd) {
    ULONGLONG now=GetTickCount64();
    if (!alive() || readLong(&s->failed)) { DestroyWindow(hwnd); return; }
    if (readLong(&s->ready)!=7) {
        if (now-began>5000) { InterlockedExchange(&s->failed,8); DestroyWindow(hwnd); }
        return;
    }
    BOOL foreground=GetForegroundWindow()==hwnd && !IsIconic(hwnd);
    if (s->sustained && !dry && group==2 && !armed && now-quietSince<15000) {
        WCHAR wait[192];
        swprintf_s(wait,192,L"测试空闲后第一键\r\n\r\n请先不要按键，等 %llu 秒后按提示操作。提前按空格会重新计时。",
            (15999-(now-quietSince))/1000);
        SetWindowTextW(label,wait);
        return;
    }
    if (s->sustained && !dry && group==3 && !loss) {
        SetWindowTextW(label,L"测试切回后的第一键\r\n\r\n请用鼠标点一下其他窗口，再点回此白色区域。\r\n\r\n回来后按提示操作。");
        return;
    }
    if (!dry && foreground && !readLong(&s->active) && !settle) {
        if (!armed) armed=now;
        InterlockedExchange(&s->active,1);
    }
    Channel *c=s->data[group];
    LONG done=0;
    for (int i=0;i<NCHANNEL;++i) {
        LONG ups=readLong(&c[i].ups);
        if (ups>done) done=ups;
    }
    // A blocked edge may have neither WM_INPUT nor WM_KEYUP. A missed
    // callback may only reach the window. Count neither stream twice.
    if ((done>=TAPS || dry) && !settle) settle=now+(dry?50:500);
    if (settle && now>=settle) {
        InterlockedExchange(&s->active,0);
        report(dry?"setup_check":"group_end");
        if (++group==stages()) { complete=TRUE; DestroyWindow(hwnd); return; }
        begin();
        return;
    }
    WCHAR text[512];
    swprintf_s(text,512,L"双钩子对照    第 %d / %d 组     剩余 %llu 秒\r\n\r\n"
        L"%ls\r\n\r\n本组已松开 %ld / %d 次。等组号变化再继续。\r\n\r\n"
        L"仅测试此窗口内的空格，部分组会拦截。失焦暂停。\r\n"
        L"无需输入文字。可随时关闭，全部完成后自动退出。\r\n\r\n"
        L"如已按满三次仍不换组，请等两秒后双击下方空白处。",
        group+1-(s->resumeOnly?2:0),stages()-(s->resumeOnly?2:0),(s->until-now)/1000,
        dry?L"正在检查各组设置，无需按键。":!foreground?L"请单击白色区域继续。":
        settle?L"请暂停，正在换组。":L"请轻按并松开空格 3 次，不要长按。",done,TAPS);
    SetWindowTextW(label,text);
}
static LRESULT CALLBACK panelProc(HWND hwnd,UINT msg,WPARAM w,LPARAM l) {
    switch (msg) {
    case WM_TIMER:
        if (waiting) {
            if (GetTickCount64()>=s->until) DestroyWindow(hwnd);
        } else tick(hwnd);
        return 0;
    case WM_LBUTTONDOWN:
        if (waiting) waiting=FALSE;
        return 0;
    case WM_ACTIVATE:
        if (!waiting && LOWORD(w)==WA_INACTIVE) {
            InterlockedExchange(&s->active,0);
            ++loss;
        }
        break;
    case WM_LBUTTONDBLCLK:
        if (current()>=0 && HIWORD(l)>225 && !settle && GetTickCount64()-began>2000) {
            printf("manual group=%d\n",group+1);
            settle=GetTickCount64()+500;
        }
        return 0;
    case WM_DESTROY:
        InterlockedExchange(&s->active,0);
        InterlockedExchange(&s->stop,1);
        KillTimer(hwnd,1);
        PostQuitMessage(0);
        return 0;
    }
    return DefWindowProcW(hwnd,msg,w,l);
}
int WINAPI wWinMain(HINSTANCE inst,HINSTANCE prev,PWSTR args,int show) {
    (void)prev; (void)show;
    if (!wcsncmp(args,L"--participant ",14)) return participant(args);
    BOOL resumeOnly=!lstrcmpW(args,L"--resume") || !lstrcmpW(args,L"--check-resume");
    dry=!lstrcmpW(args,L"--check") || !lstrcmpW(args,L"--check-resident") || !lstrcmpW(args,L"--check-resume");
    BOOL sustained=resumeOnly || !lstrcmpW(args,L"--resident") || !lstrcmpW(args,L"--check-resident");
    if (!dry && !sustained && lstrcmpW(args,L"--test")) return 9;
    SECURITY_ATTRIBUTES sa={sizeof sa,NULL,TRUE};
    mapping=CreateFileMappingW(INVALID_HANDLE_VALUE,&sa,PAGE_READWRITE,0,sizeof *s,NULL);
    if (!mapping || !(s=MapViewOfFile(mapping,FILE_MAP_ALL_ACCESS,0,0,sizeof *s))) return 10;
    s->stage=-1;
    s->sustained=sustained;
    s->resumeOnly=resumeOnly;
    if (resumeOnly) group=2;
    s->owner=GetCurrentProcessId();
    s->until=GetTickCount64()+DEADLINE;
    WNDCLASSW wc={0};
    wc.style=CS_DBLCLKS;
    wc.hInstance=inst;
    wc.lpfnWndProc=panelProc;
    wc.lpszClassName=L"MyKVMVisiblePairProbe";
    wc.hCursor=LoadCursorW(NULL,IDC_ARROW);
    wc.hbrBackground=(HBRUSH)(COLOR_WINDOW+1);
    if (!RegisterClassW(&wc)) return 11;
    s->panel=CreateWindowW(wc.lpszClassName,sustained?L"MyKVM 常驻双钩子验证":L"MyKVM 原生双钩子对照",
        WS_OVERLAPPED|WS_CAPTION|WS_SYSMENU|WS_MINIMIZEBOX,
        CW_USEDEFAULT,CW_USEDEFAULT,560,340,NULL,NULL,inst,NULL);
    if (!s->panel) return 12;
    label=CreateWindowW(L"STATIC",L"",WS_CHILD|WS_VISIBLE,18,16,518,205,s->panel,NULL,inst,NULL);
    if (!label || !SetTimer(s->panel,1,50,NULL)) return 13;
    MSG m;
    waiting=sustained && !dry;
    if (waiting) {
        s->until=GetTickCount64()+600000;
        SetWindowTextW(label,L"常驻双钩子验证\r\n\r\n单击此窗口白色区域开始，看到按键提示后再按空格。\r\n\r\n尚未安装钩子。开始后限时 3 分钟，可随时关闭。");
    }
    if (!dry) ShowWindow(s->panel,SW_SHOWNORMAL);
    while (waiting) {
        if (GetMessageW(&m,NULL,0,0)<=0) return 0;
        DispatchMessageW(&m);
    }
    s->until=GetTickCount64()+DEADLINE;
    tasks[0]=CreateThread(NULL,0,host,NULL,0,NULL);
    tasks[1]=child(1);
    // In the abbreviated run, explicitly install the primary first.
    if (resumeOnly) {
        InterlockedExchange(&s->stage,group);
        ULONGLONG timeout=GetTickCount64()+3000;
        while ((readLong(&s->ready)&3)!=3 && GetTickCount64()<timeout) Sleep(5);
        if ((readLong(&s->ready)&3)!=3) InterlockedExchange(&s->failed,17);
    }
    tasks[2]=child(2);
    if (!tasks[0] || !tasks[1] || !tasks[2]) InterlockedExchange(&s->failed,14);
    if (!resumeOnly) begin();
    else began=quietSince=GetTickCount64();
    printf("start dry=%d pid=%lu background=%lu witness=%lu\n",dry,s->owner,
        GetProcessId(tasks[1]),GetProcessId(tasks[2]));
    fflush(stdout);
    while (GetMessageW(&m,NULL,0,0)>0) {
        if (m.hwnd==s->panel && (m.message==WM_KEYDOWN || m.message==WM_KEYUP) &&
            m.wParam==VK_SPACE && group<stages()) {
            if (current()==group) record(group,WINDOW,m.time,m.message==WM_KEYUP);
            else if (sustained && group==2 && !armed) quietSince=GetTickCount64();
        }
        DispatchMessageW(&m);
    }
    InterlockedExchange(&s->stop,1);
    for (int i=0;i<3;++i) {
        DWORD rc=99;
        if (tasks[i] && WaitForSingleObject(tasks[i],3000)==WAIT_OBJECT_0) {
            if (i) GetExitCodeProcess(tasks[i],&rc);
            else GetExitCodeThread(tasks[i],&rc);
        }
        if (tasks[i]) CloseHandle(tasks[i]);
        printf("role=%d exit=%lu\n",i,rc);
        if (rc && !s->failed) InterlockedExchange(&s->failed,15);
    }
    if (!complete) report("partial");
    printf("end complete=%d failed=%ld installed=%ld removed=%ld sink_removed=%ld\n",
        complete,s->failed,s->installed,s->removed,s->rawRemoved);
    return complete && !s->failed && s->installed==(resumeOnly?2:sustained?3:6) &&
        s->removed==s->installed && s->rawRemoved==(sustained?1:2) ? 0 : 16;
}
