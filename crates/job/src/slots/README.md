# Slots

## What it does

Names what a line about the system's partitions and images may hold, for `?` and Tab in the management portal and for the shell completion of `job`. These are the four value kinds of the `system image` and `system partition` routes:

- `system_image`: the images under `[system] images`, each with its state as the program `[system] program` reads it (configured, built, installed or activated).
- `image_package`: the packages one image adds, from its `packages` file. It needs the image's name, which the names request carries as `name`.
- `partition`: a and b, with the one the running system booted from (the kernel parameter `[system] slot_parameter`).
- `package`: the package names in the file `[system] packages`, `NAME REPOSITORY` per line, with the repository as the description.

A missing setting, file or directory names nothing. Nothing here writes, and the lines themselves still run as `system slot WORDS`.

## How to test

`cargo test -p job --bin job -- slots` names images with their state, an image's added packages (refused for a name that is not an image's), package names by prefix with their repository and nothing when the list is missing, and the running partition, all against a directory the test makes.
