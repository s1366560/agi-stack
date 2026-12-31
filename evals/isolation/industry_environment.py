"""Harbor 0.32 Linux I/O through gVisor. Engine cp cannot see the guest overlay."""

import asyncio

from harbor.environments.docker.docker import DockerEnvironment
from harbor.environments.docker.docker_unix import UnixOps


class GuestIO(UnixOps):
    async def upload_file(self, source_path, target_path):
        await self._upload_file_with_tar(source_path, target_path)

    async def _copy_dir_in(self, source_dir, target_dir):
        await self._upload_dir_with_tar(source_dir, target_dir)

    async def _stream(self, service, command, stream, limit):
        container = await self._resolve_service_container(service)
        process = await asyncio.create_subprocess_exec(
            *type(self._env)._engine_cmd("exec", "-u", "root", container, *command),
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL,
        )
        try:
            while data := await process.stdout.read(65536):
                limit -= len(data)
                if limit < 0:
                    raise RuntimeError("Oversized benchmark output")
                stream.write(data)
            if await process.wait():
                raise RuntimeError("Missing benchmark output")
        finally:
            if process.returncode is None:
                process.kill()
                await process.communicate()

    async def _copy_out(self, service, source_path, target):
        with target.open("xb") as output:
            await self._stream(service, ["cat", "--", source_path], output, 8 << 20)

    async def _archive_dir(self, service, source_dir, archive):
        await self._stream(
            service, ["tar", "cf", "-", "-C", source_dir, "."], archive, 32 << 20
        )
        archive.seek(0)


class GVisorEnvironment(DockerEnvironment):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self._platform = GuestIO(self)
