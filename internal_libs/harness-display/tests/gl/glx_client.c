/* A minimal GLX client: create a window, a GLX context, draw a coloured triangle, swap.
 *
 * This is the S4/S5 acceptance probe in miniature: what a graphical application needs in order to
 * use GL on a server that has no GPU. It prints what it found at each step and exits non-zero when a
 * step is unavailable, so the server's log and the probe agree about where it stopped.
 */
#include <GL/gl.h>
#include <GL/glx.h>
#include <X11/Xlib.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static int fail(const char *what) { fprintf(stderr, "FAIL %s\n", what); return 1; }

int main(int argc, char **argv) {
    int width = 200, height = 150;
    int swap_timeout_ms = 3000;
    int at_x = 10, at_y = 10;
    if (argc > 1) width = atoi(argv[1]);
    if (argc > 2) height = atoi(argv[2]);
    if (argc > 3) swap_timeout_ms = atoi(argv[3]);
    if (argc > 4) at_x = atoi(argv[4]);
    if (argc > 5) at_y = atoi(argv[5]);

    Display *display = XOpenDisplay(NULL);
    if (!display) return fail("XOpenDisplay");
    int screen = DefaultScreen(display);
    printf("display ok: %dx%d\n", DisplayWidth(display, screen), DisplayHeight(display, screen));

    int glx_major = 0, glx_minor = 0;
    if (!glXQueryVersion(display, &glx_major, &glx_minor)) return fail("glXQueryVersion");
    printf("glx version: %d.%d\n", glx_major, glx_minor);

    int attributes[] = { GLX_RGBA, GLX_DEPTH_SIZE, 16, GLX_DOUBLEBUFFER, None };
    XVisualInfo *visual = glXChooseVisual(display, screen, attributes);
    if (!visual) return fail("glXChooseVisual");
    printf("visual: 0x%lx depth %d\n", visual->visualid, visual->depth);

    Window root = RootWindow(display, screen);
    XSetWindowAttributes window_attributes;
    window_attributes.colormap = XCreateColormap(display, root, visual->visual, AllocNone);
    window_attributes.event_mask = ExposureMask | StructureNotifyMask;
    Window window = XCreateWindow(display, root, at_x, at_y, (unsigned)width, (unsigned)height, 0,
                                  visual->depth, InputOutput, visual->visual,
                                  CWColormap | CWEventMask, &window_attributes);
    XMapWindow(display, window);
    XSync(display, False);
    printf("window: 0x%lx\n", (unsigned long)window);

    GLXContext context = glXCreateContext(display, visual, NULL, True);
    if (!context) return fail("glXCreateContext");
    if (!glXMakeCurrent(display, window, context)) return fail("glXMakeCurrent");
    printf("context ok: %s / %s\n", (const char *)glGetString(GL_RENDERER), (const char *)glGetString(GL_VERSION));
    printf("direct: %d\n", glXIsDirect(display, context));

    glViewport(0, 0, width, height);
    glClearColor(0.13f, 0.53f, 1.0f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT);
    glFinish();
    glXSwapBuffers(display, window);
    XSync(display, False);
    printf("SWAPPED\n");

    /* Hold the window on screen for the caller to capture, then leave. */
    int held = 0;
    while (held < swap_timeout_ms) {
        while (XPending(display)) {
            XEvent event;
            XNextEvent(display, &event);
        }
        struct timespec pause = { 0, 50 * 1000 * 1000 };
        nanosleep(&pause, NULL);
        held += 50;
    }
    glXMakeCurrent(display, None, NULL);
    glXDestroyContext(display, context);
    XDestroyWindow(display, window);
    XCloseDisplay(display);
    return 0;
}
