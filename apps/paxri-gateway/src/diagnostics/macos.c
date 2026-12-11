#include <os/log.h>
#include <pthread.h>

static pthread_once_t once = PTHREAD_ONCE_INIT;
static os_log_t gateway;

static void create_log(void) {
    gateway = os_log_create("org.paxri.gateway", "gateway");
}

void paxri_os_log(int priority, const char *message) {
    pthread_once(&once, create_log);
    os_log_type_t type = OS_LOG_TYPE_DEFAULT;
    switch (priority) {
        case 3: type = OS_LOG_TYPE_ERROR; break;
        case 6: type = OS_LOG_TYPE_INFO; break;
        case 7: type = OS_LOG_TYPE_DEBUG; break;
    }
    os_log_with_type(gateway, type, "%{public}s", message);
}
