# Storing configurations in the kernel and then returning them to the module at startup

- I tried implementing this idea in the kernel using several approaches.

    1) Storing paths
    This assumed that the kernel would first read the configurations, distribute them among the modules, call their validation, which would then read the files again. The kernel would then process the validation results and launch the modules themselves, and the modules would then read the files from your poor disk again (reading the same files three times).
    **This approach was rejected because the load on disk, RAM, and other resources would be unacceptable.**
    2) The kernel stores only the phantom structures returned by the module after validation. This helped reduce the disk load slightly, but I don't see the point in implementing this method as it significantly increases the code load.
    3) The module is supposed to store its internal configuration types within its storage after validation. This method is currently in use, but it still requires at least two disk reads, and the "scety check" command causes the module to create and save unnecessary structures. I'm currently trying to come up with another optimal solution that will address the issues of the previous solutions without adding too much code.