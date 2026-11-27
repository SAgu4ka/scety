# Storing configurations in the kernel and then returning them to the module at startup

### Rejected Solutions

- I tried implementing this idea in the kernel using several approaches.

    1) Storing paths
    This assumed that the kernel would first read the configurations, distribute them among the modules, call their validation, which would then read the files again. The kernel would then process the validation results and launch the modules themselves, and the modules would then read the files from your poor disk again (reading the same files three times).
    **This approach was rejected because the load on disk, RAM, and other resources would be unacceptable.**
    2) The kernel stores only the phantom structures returned by the module after validation. This helped reduce the disk load slightly, but I don't see the point in implementing this method as it significantly increases the code load.
    3) The module is supposed to store its internal configuration types in its storage after validation. This method still requires at least two reads from disk, and the "scety check" command forces the module to create and save unnecessary structures.

### In the End

I found a solution that seems quite optimal in terms of memory and system load. Scety core parses the data first into a neutral toml::Value structure and then into the technically required one. It then passes a copy to the module, which doesn't force the module to read the data from disk and allows it to parse it very easily and quickly into the required structure.