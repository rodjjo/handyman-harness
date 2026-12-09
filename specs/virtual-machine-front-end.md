# Virtual Machine support

We implemented virtual machine support for our harness. They live in an isolated network only accessible in
the workspace, and by the bash tool call in that namespace. Virtual machines can have exposed ports so the
host can access services inside. Virtual machines can have a shared folder in the workspace, so we can share
configuration/files with them. The agent and the user can control virtual machines, can install based on a
recipe and can define a custom installation image for it.

## Feature list

1) Images - Allow the user to upload and configure disk images of three kinds: base image, installation
   images and firmware. An image gets into the library by **upload** (the bytes are in this browser),
   by **download from an `http(s)` URL** (the harness fetches it), or by **import from a path** on the
   machine that runs the harness.
2) Recipes - Allow us to define a named set of settings, so we and the agent can use it to create new
   virtual machines.
3) Virtual machines - The virtual machines we create and run.
4) Private network - A user mode network implemented from scratch where we plug our VMs and give them
   network and internet access.
5) VNC support - We allow the user to view/control the running VM.
6) Serial console - We allow the user to access VMs that have an exposed serial tty.

## Frontend

We currently have a very basic and disorganized front end for managing our VMs, images and recipes.
This spec is just about improving the front end.

### Frontend - Workspace settings

When we open the workspace settings we see a vertical dialog that scrolls vertically and crops the elements.
We need to increase the width and work with three columns of components; the Save and Cancel buttons are
fine.

### Frontend - Notebook at the right

We have tabs with Files, Tool box and skills.
We need to create a tab for VM related elements and inside that tab we need another notebook with three tabs:

* VM list - A sub tab that shows a list of running VMs at that workspace; the list is auto-scrollable, the
user can select a VM, buttons at the top can start/stop/restart/show running/show info/configure the selected
VM, plus one to delete and another to create (buttons have no caption, they show a hint and have icons to
represent the action).
Each element of the list only shows the name of the VM (we have an info button that opens a dialog with
detailed information).
The button that removes a VM asks for confirmation. The button to stop/restart also asks for confirmation.
* Recipe list - A sub tab that shows a list of recipes with buttons at the top to manage the selection
(create, delete, edit)
* Image list - A sub tab that shows a list of images we uploaded, with buttons at the top (add, edit and
remove). *Add* opens the image dialog, whose three doors are upload, download from an `http(s)` URL and
import from a path on this machine.

### Frontend - The dialog that runs the VM

The dialog that runs the VM should be very simple: it only shows a thin bar on the top with the name of the
VM, a tab to alternate between VNC and Console (if the console is in use), a button to maximize/restore and a
button to close the dialog; everything else is the VNC display. When the VNC display is not connected it
shows "not using the display" without resizing the dialog (the dialog has the same size even if the VM is not
using the display), and the dialog has 80% of the vertical space. Its **width follows the guest's own
screen** — the dialog is as wide as the framebuffer's aspect ratio makes it, so the picture is the dialog's
shape rather than a letterboxed strip inside a fixed width — and it is never narrower than it is tall: before
a framebuffer has arrived, and for a guest taller than it is wide, the dialog is square. When maximized
the VM dialog fills the entire browser region with a thin bar on the top that displays only the enable/disable
controls button and the button to restore.
This dialog upscales the VNC display and the console to the maximum view area, so we no longer have that
small display that makes the VM hard to see.

The console is a **terminal**, not a log with an input line under it: the pane is `xterm.js`, so the
guest's output and the operator's keystrokes are one surface — a prompt answers, `Ctrl+C` interrupts,
arrows and the guest's colours work — and the split the pane used to have is gone. Closing the dialog
(or reloading the page) and coming back shows the output that arrived in the meantime, because the
harness keeps a bounded scrollback per machine and the pane asks for it from the beginning. It stays
view-only until the operator hands the guest over with the same controls toggle the screen has.

The dialog that **creates** a VM is a form, and its shape follows its fields: 80% of the vertical space, and
a width of the height + 20% — not the screen-width box the display gets, which left most of the form's width
empty.

### Frontend - The dialog that shows the VM info

It's a dialog that shows all the VM information in a scrollable region with a close button outside it.
The information is grouped in categories.

### Frontend - The dialog that edits the VM settings

It allows us to configure the disk, CPU, RAM and other settings.
The **name** is the first field: it is what the machine is called in the panel, in this dialog's title
and on the workspace's network (`vm-<name>`), while its id — what the disk, the console and the leases
hang off — never changes. Renaming is a stopped machine's gesture, like every other field here: the
dialog disables it and says the backend's own sentence while the machine runs.
The shared folder lets us define a directory inside the workspace (relative to it).
The port configuration is a complete table where we can select a mapping to edit using a small modal.
The port configuration has buttons to add, edit and delete an entry in the list.
The small modal for port settings allows us to define the bind IP (defaults to 127.0.0.1), the exposed port,
the port inside the VM and choose between TCP and UDP from a dropdown.

### Frontend - The dialog that edits a recipe

It follows the pattern of the other dialogs: a scrolling list of recipes, with buttons outside the scroll
region to add, edit and delete the selected element.

### Frontend - The dialog that edits images

It allows us to set the name and other information of the image without replacing the disk.
The dialog has two modes of operation: edit and add (the difference is that edit does not show the
source components, because the bytes are not in play).

**The add mode has three doors**, chosen once above the fields, and the operator asked for all three:
**upload a file** from this browser, **download from a URL** (the *server* fetches the `http(s)`
address — the operator's own connection is never used, and the progress is the answer's stream), and
**import from a path** already on the machine that runs the harness. Everything the three share — kind,
name, architecture, machine type, format — is one set of fields, so switching door keeps what has been
typed and only the source line changes; the button says the verb of the door it will use. The upload
draws a determinate bar from `upload.onprogress`; the download draws the bar from the server's own
`{"received","total"}` lines, and leaves it **indeterminate** when the origin sent no `Content-Length`;
the import copies on this machine and has no bar, only the wait.
