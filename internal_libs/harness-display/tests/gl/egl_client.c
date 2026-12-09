/* A minimal EGL/GLES2 client: the same probe as `glx_client.c` for the EGL path.
 *
 * EGL on X11 is what a modern toolkit (GTK4, Qt, a browser) uses, so "software GL/GLES supported"
 * means this one works too. It prints each step and exits non-zero at the first that is unavailable.
 */
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <X11/Xlib.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

static int fail(const char *what) { fprintf(stderr, "FAIL %s\n", what); return 1; }

int main(int argc, char **argv) {
    int width = 200, height = 150, hold_ms = 3000;
    int at_x = 10, at_y = 10;
    if (argc > 1) width = atoi(argv[1]);
    if (argc > 2) height = atoi(argv[2]);
    if (argc > 3) hold_ms = atoi(argv[3]);
    if (argc > 4) at_x = atoi(argv[4]);
    if (argc > 5) at_y = atoi(argv[5]);

    Display *xdisplay = XOpenDisplay(NULL);
    if (!xdisplay) return fail("XOpenDisplay");
    int screen = DefaultScreen(xdisplay);
    Window root = RootWindow(xdisplay, screen);
    Window window = XCreateSimpleWindow(xdisplay, root, at_x, at_y, (unsigned)width, (unsigned)height, 0,
                                        BlackPixel(xdisplay, screen), BlackPixel(xdisplay, screen));
    XMapWindow(xdisplay, window);
    XSync(xdisplay, False);

    EGLDisplay display = eglGetDisplay((EGLNativeDisplayType)xdisplay);
    if (display == EGL_NO_DISPLAY) return fail("eglGetDisplay");
    EGLint major = 0, minor = 0;
    if (!eglInitialize(display, &major, &minor)) return fail("eglInitialize");
    printf("egl version: %d.%d\n", major, minor);

    const EGLint config_attributes[] = {
        EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
        EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
        EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
        EGL_NONE
    };
    EGLConfig config;
    EGLint config_count = 0;
    if (!eglChooseConfig(display, config_attributes, &config, 1, &config_count) || config_count < 1) {
        return fail("eglChooseConfig");
    }

    EGLSurface surface = eglCreateWindowSurface(display, config, (EGLNativeWindowType)window, NULL);
    if (surface == EGL_NO_SURFACE) return fail("eglCreateWindowSurface");

    const EGLint context_attributes[] = { EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE };
    EGLContext context = eglCreateContext(display, config, EGL_NO_CONTEXT, context_attributes);
    if (context == EGL_NO_CONTEXT) return fail("eglCreateContext");
    if (!eglMakeCurrent(display, surface, surface, context)) return fail("eglMakeCurrent");
    printf("renderer: %s / %s\n", glGetString(GL_RENDERER), glGetString(GL_VERSION));

    /* 0.13, 0.53, 1.0 is #2187ff, the colour the GLX probe checks too. */
    glViewport(0, 0, width, height);
    glClearColor(0.13f, 0.53f, 1.0f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glFinish();
    if (!eglSwapBuffers(display, surface)) return fail("eglSwapBuffers");
    printf("SWAPPED\n");

    int held = 0;
    while (held < hold_ms) {
        while (XPending(xdisplay)) { XEvent event; XNextEvent(xdisplay, &event); }
        struct timespec pause = { 0, 50 * 1000 * 1000 };
        nanosleep(&pause, NULL);
        held += 50;
    }

    eglMakeCurrent(display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglDestroySurface(display, surface);
    eglDestroyContext(display, context);
    eglTerminate(display);
    XDestroyWindow(xdisplay, window);
    XCloseDisplay(xdisplay);
    return 0;
}
