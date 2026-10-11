# Install Oxibooru

## Prerequisites

This guide assumes that you have Docker and the Docker Compose plugin (`docker compose`) already installed.

## Installing

1. **Download the source**

    ```sh
    git clone https://github.com/maurohoracio/oxibooru-jxl-support
    cd oxibooru-jxl-support
    ```

2. **Configure the application**

    ```sh
    cp server/config.toml.dist server/config.toml
    ```

    Open the `config.toml` in an editor of your choice to change the server configuration. It's *strongly recommended* to at least change these fields:

    - password_secret
    - content_secret

    These fields cannot be easily changed once the database is initialized.

    Any fields not present will default to their corresponding value in the original `config.toml.dist`, so feel free to remove fields that are unneeded or irrelevant.

3. **Pick a compose file**

    There are two compose files, both self-contained (no `.env` file needed — everything is set
    directly in the file; edit it in place if you want different credentials, ports, etc.):

    - **`docker-compose-2.yml`** — builds the server and client images from source. Use this
      unless you're deploying pre-built images from a registry.
    - **`docker-compose.yml`** — pulls pre-built images instead of building. Points at a
      specific registry namespace by default; edit its `image:` fields to point at wherever
      you've published your own images (see [`server/BUILD.md`](../server/BUILD.md#publishing-images-to-a-registry))
      before using it.

    Data and database storage use named Docker volumes in both files, so there's no host mount
    directory to `chown` beforehand.

4. **Build (or pull) and run it**

    Build from source and start:

    ```sh
    docker compose -f docker-compose-2.yml up -d --build
    ```

    ...or, once you have images published to a registry:

    ```sh
    docker compose pull
    docker compose up -d
    ```

    To view/monitor the application logs:

    ```sh
    docker compose logs -f
    # (CTRL+C to exit)
    ```

    If your changes aren't taking effect in a rebuild, add `--no-cache` to the `--build` /
    `docker compose build` step.

    **Performance tip:** if you're building yourself, add a `build.args` block with
    `TARGET_CPU: native` to the `server` service in whichever compose file you're using
    (neither sets it by default). This targets the Rust compiler at your exact CPU, which can
    measurably speed up image decoding and reverse search — at the cost of a binary that may
    not run on other machines.

    There are no default credentials for the installation. Instead, the first user registered via the UI will have `administrator` rank. All subsequent users will have rank specified by `default_user_rank` in the `config.toml`.

    **Note:** The `config.toml` must be readable by uid 1000 inside the container, which is usually the case for typical setups. If the server reports `Permission denied` on startup, run `chmod o+r server/config.toml`.

## Updating

Back up your data and SQL volumes first. Database migrations are applied automatically when the server starts, and going back to an older version afterwards may not be possible.

1. **Get the new version**

    ```sh
    git pull
    ```

2. **Rebuild (or pull) and recreate the containers**

    When building from source:

    ```sh
    docker compose -f docker-compose-2.yml up -d --build
    ```

    ...or, when using images from a registry:

    ```sh
    docker compose pull
    docker compose up -d
    ```

    Pulling or building alone does not update a running instance; the containers must be recreated from the new images.

3. **Check that the update took effect**

    The build date in the footer of the home page should match when the client image was built.
