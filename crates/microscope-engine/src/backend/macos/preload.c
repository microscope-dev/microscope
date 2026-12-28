/*
 * Minimal macOS preload constructor embedded in `microscope` and injected via
 * `DYLD_INSERT_LIBRARIES` for launched targets.
 *
 * Before user dylib constructors or `main()` run, looks up the parent's
 * handoff receive port by bootstrap service name (`MICROSCOPE_PRELOAD_PORT`,
 * falling back to `mach_ports_lookup` for legacy unnamed ports), installs a
 * `pthread_atfork` child handler so `fork()` children report back too, sends
 * `mach_task_self()` + `pid` + `ppid` + a send-once reply port in a 48-byte
 * complex Mach message, and blocks until the parent replies with
 * MSG_ID_PRELOAD_GO_AHEAD (0x4d530002) or closes the send-once right.
 */

#include <mach/mach.h>
#include <pthread.h>
#include <servers/bootstrap.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ptrace.h>
#include <unistd.h>

#define MICROSCOPE_MSG_ID_PRELOAD_HANDOFF 0x4d530001u
#define MICROSCOPE_MSG_ID_PRELOAD_GO_AHEAD_STOP 0x4d530003u
#define MICROSCOPE_MSG_ID_PRELOAD_FORK_HANDOFF 0x4d530004u

struct microscope_preload_handoff_msg {
    mach_msg_header_t header;
    mach_msg_body_t body;
    mach_msg_port_descriptor_t task_port;
    uint32_t pid;
    uint32_t ppid;
};

struct microscope_go_ahead_reply {
    mach_msg_header_t header;
    mach_msg_trailer_t trailer;
};

_Static_assert(sizeof(struct microscope_preload_handoff_msg) == 48,
               "handoff message size must match wire.rs");
_Static_assert(offsetof(struct microscope_preload_handoff_msg, pid) == 40,
               "handoff pid offset must match wire.rs");
_Static_assert(offsetof(struct microscope_preload_handoff_msg, ppid) == 44,
               "handoff ppid offset must match wire.rs");

static char g_service_name[128];
static int g_atfork_installed = 0;

static int should_self_trace(void) {
    const char *env = getenv("MICROSCOPE_PRELOAD_TRACE_PPID");
    if (env == NULL || *env == '\0') {
        return 0;
    }
    uint64_t val = 0;
    for (const char *p = env; *p != '\0'; ++p) {
        if (*p < '0' || *p > '9') {
            return 0;
        }
        val = val * 10u + (uint64_t)(*p - '0');
    }
    return val > 0 && (pid_t)val == getppid();
}

static mach_port_t lookup_inherited_fork_port(void) {
    exception_mask_t masks[4];
    mach_msg_type_number_t count = 4;
    mach_port_t ports[4];
    exception_behavior_t behaviors[4];
    thread_state_flavor_t flavors[4];
    if (task_get_exception_ports(mach_task_self(), EXC_MASK_EMULATION, masks,
                                 &count, ports, behaviors,
                                 flavors) != KERN_SUCCESS ||
        count == 0) {
        return MACH_PORT_NULL;
    }

    mach_port_t parent_port = ports[0];
    for (mach_msg_type_number_t i = 1; i < count; ++i) {
        if (MACH_PORT_VALID(ports[i])) {
            (void)mach_port_deallocate(mach_task_self(), ports[i]);
        }
    }
    return MACH_PORT_VALID(parent_port) ? parent_port : MACH_PORT_NULL;
}

static int register_parent_port_for_fork(mach_port_t parent_port) {
    if (!MACH_PORT_VALID(parent_port)) {
        return 0;
    }
    /*
     * Store the handoff send right in XNU's unused `EXC_MASK_EMULATION` task
     * exception slot. Unlike `mach_ports_register` (which XNU clears on fork),
     * task exception ports are inherited verbatim across every `fork()`, and
     * reading them back via `task_get_exception_ports` is a pure kernel MIG
     * RPC into stack arrays (zero libxpc/libdispatch/malloc calls).
     */
    return task_set_exception_ports(mach_task_self(), EXC_MASK_EMULATION,
                                    parent_port, EXCEPTION_DEFAULT,
                                    THREAD_STATE_NONE) == KERN_SUCCESS;
}

static mach_port_t lookup_parent_port(int allow_registered_fallback) {
    mach_port_t parent_port = MACH_PORT_NULL;
    if (g_service_name[0] != '\0') {
        mach_port_t bp = MACH_PORT_NULL;
        if (task_get_special_port(mach_task_self(), TASK_BOOTSTRAP_PORT, &bp) ==
                KERN_SUCCESS &&
            MACH_PORT_VALID(bp)) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
            kern_return_t kr =
                bootstrap_look_up(bp, g_service_name, &parent_port);
#pragma clang diagnostic pop
            (void)mach_port_deallocate(mach_task_self(), bp);
            if (kr == KERN_SUCCESS && MACH_PORT_VALID(parent_port)) {
                return parent_port;
            }
        }
        return MACH_PORT_NULL;
    }

    if (!allow_registered_fallback) {
        return MACH_PORT_NULL;
    }

    mach_port_t self = mach_task_self();
    mach_port_array_t ports = NULL;
    mach_msg_type_number_t count = 0;
    if (mach_ports_lookup(self, &ports, &count) != KERN_SUCCESS ||
        ports == NULL || count == 0) {
        return MACH_PORT_NULL;
    }

    parent_port = ports[0];
    for (mach_msg_type_number_t i = 1; i < count; ++i) {
        if (MACH_PORT_VALID(ports[i])) {
            (void)mach_port_deallocate(self, ports[i]);
        }
    }
    (void)vm_deallocate(self, (vm_address_t)ports,
                        (vm_size_t)(count * sizeof(mach_port_t)));
    return MACH_PORT_VALID(parent_port) ? parent_port : MACH_PORT_NULL;
}

static int send_handoff(mach_port_t parent_port, uint32_t msg_id) {
    mach_port_t self = mach_task_self();
    mach_port_t reply_port = MACH_PORT_NULL;
    if (mach_port_allocate(self, MACH_PORT_RIGHT_RECEIVE, &reply_port) !=
        KERN_SUCCESS) {
        (void)mach_port_deallocate(self, parent_port);
        return 0;
    }

    struct microscope_preload_handoff_msg msg;
    msg.header.msgh_bits = MACH_MSGH_BITS_COMPLEX |
                           MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND,
                                          MACH_MSG_TYPE_MAKE_SEND_ONCE);
    msg.header.msgh_size = sizeof(msg);
    msg.header.msgh_remote_port = parent_port;
    msg.header.msgh_local_port = reply_port;
    msg.header.msgh_voucher_port = MACH_PORT_NULL;
    msg.header.msgh_id = (mach_msg_id_t)msg_id;

    msg.body.msgh_descriptor_count = 1;
    msg.task_port.name = self;
    msg.task_port.pad1 = 0;
    msg.task_port.pad2 = 0;
    msg.task_port.disposition = MACH_MSG_TYPE_COPY_SEND;
    msg.task_port.type = MACH_MSG_PORT_DESCRIPTOR;

    msg.pid = (uint32_t)getpid();
    msg.ppid = (uint32_t)getppid();

    int stop_after = 0;
    kern_return_t kr = mach_msg(&msg.header, MACH_SEND_MSG, sizeof(msg), 0,
                                MACH_PORT_NULL, MACH_MSG_TIMEOUT_NONE,
                                MACH_PORT_NULL);
    if (kr == KERN_SUCCESS) {
        struct microscope_go_ahead_reply reply;
        if (mach_msg(&reply.header, MACH_RCV_MSG, 0, sizeof(reply),
                     reply_port, MACH_MSG_TIMEOUT_NONE, MACH_PORT_NULL) ==
            KERN_SUCCESS) {
            stop_after =
                ((uint32_t)reply.header.msgh_id ==
                 MICROSCOPE_MSG_ID_PRELOAD_GO_AHEAD_STOP);
        }
    }

    (void)mach_port_destruct(self, reply_port, 0, 0);
    (void)mach_port_deallocate(self, parent_port);
    return stop_after;
}

/*
 * Runs in the child after fork() via pthread_atfork. Must stay strictly free of
 * libxpc / libdispatch / malloc calls (e.g. bootstrap_look_up) so forking from
 * a multi-threaded parent never deadlocks on inherited userland locks. Instead
 * we read the parent handoff port inherited across fork() from XNU's
 * `EXC_MASK_EMULATION` slot via `task_get_exception_ports` and send the handoff
 * directly with `mach_msg`.
 */
static void microscope_preload_after_fork(void) {
    mach_port_t parent_port = lookup_inherited_fork_port();
    if (!MACH_PORT_VALID(parent_port)) {
        return;
    }
    (void)send_handoff(parent_port, MICROSCOPE_MSG_ID_PRELOAD_FORK_HANDOFF);
}

__attribute__((constructor, visibility("hidden")))
static void microscope_preload_handoff(void) {
    const char *service = getenv("MICROSCOPE_PRELOAD_PORT");
    if (service != NULL && *service != '\0') {
        size_t len = strlen(service);
        if (len < sizeof(g_service_name)) {
            memcpy(g_service_name, service, len + 1u);
        }
    }

    int trace_me = should_self_trace();
    if (trace_me) {
        (void)ptrace(PT_TRACE_ME, 0, (caddr_t)0, 0);
        (void)ptrace(PT_SIGEXC, 0, (caddr_t)0, 0);
    }

    mach_port_t parent_port = lookup_parent_port(1);
    if (!MACH_PORT_VALID(parent_port)) {
        return;
    }

    /*
     * Register `parent_port` in `EXC_MASK_EMULATION` while single-threaded
     * before main(), so future fork() children inherit it in the kernel without
     * ever calling non-async-signal-safe bootstrap_look_up() after fork().
     */
    if (!g_atfork_installed && register_parent_port_for_fork(parent_port)) {
        g_atfork_installed = 1;
        (void)pthread_atfork(NULL, NULL, microscope_preload_after_fork);
    }

    int stop_after = send_handoff(parent_port, MICROSCOPE_MSG_ID_PRELOAD_HANDOFF);
    if (trace_me && stop_after) {
        (void)kill(getpid(), SIGSTOP);
    }
}
