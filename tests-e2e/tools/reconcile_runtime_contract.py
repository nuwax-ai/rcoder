#!/usr/bin/env python3
"""Real isolated Compose rcoder image reconcile (`/computer/pod/restart-all`) contract.

Drives one private rcoder-only Compose project (random project name, loopback port, private
data and workspaces, automatic reclaim disabled) started from the frozen rcoder image.
Sandboxes are created through the public API on run-specific "old" tags of the local agent
and runtime images; the configuration is then switched to "new" tags that point at the very
same image IDs and rcoder is recreated. That is the state a version upgrade leaves behind:
sandboxes on the previous reference, a fresh rcoder process with an empty in-memory registry.

The contract checks the inventory, a dry run and an execution, then the physical evidence
after every restart (exactly one container, a new container identity, the same data mounts,
marker files written through the host binds), the agents answering again, limit and
identifiers behaviour on a second drift, and the lifetime of in-memory operation records.
Every restart-all call names this case's identifiers: the isolated rcoder shares the Docker
daemon with whatever else runs on the machine and must never touch it.

No LLM, no build toolchain, no daily Compose service is used or changed.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

from prod_readiness_contract import source_identity
from turso_runtime_contract import command, remove_private_config, wait_ready

REPO = Path(__file__).resolve().parents[2]
CASE_DIR = 'reconcile-runtime'
PROJECT_PREFIX = 'rcoder-reconcile-'
# preview_coordinator.enabled 的内部令牌经 env 注入（fail-fast）：与 dev compose 同源的默认 dev 令牌
PREVIEW_TOKEN = 'local-dev-preview-token-0123456789'
# docker/config.yml 里三个服务写的镜像锚点：web 一处，computer 与 builder 共用一处。
IMAGE_ANCHORS = {'web': 'dev-master-rcoder:latest', 'agent': 'dev-rcoder-agent-runner:latest'}
RUNTIME_ANCHOR = 'dev-app-runtime:latest'
IMAGE_ENV = {'web': 'E2E_RECONCILE_WEB_IMAGE', 'agent': 'E2E_RECONCILE_AGENT_IMAGE',
             'runtime': 'E2E_RECONCILE_RUNTIME_IMAGE'}
WORKSPACE_FOLDERS = ('data', 'logs', 'project_workspace', 'computer-project-workspace',
                     'userapp-workspace', 'app-workspace')
MARKER = '.e2e-reconcile-marker'
# computer 族最便宜：两个用户，用来验证 limit 与点名。
COMPUTER_USERS = 2
FAMILIES = {
    'computer': {'service_type': 'computer-agent-runner', 'stage': None, 'role': 'agent'},
    'web': {'service_type': 'web-agent-runner', 'stage': None, 'role': 'web'},
    'builder': {'service_type': 'user-app-builder', 'stage': 'dev', 'role': 'agent'},
    'prod': {'service_type': 'user-app', 'stage': 'prod', 'role': 'runtime'},
}


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, 'rb') as source:
        for chunk in iter(lambda: source.read(1 << 20), b''):
            digest.update(chunk)
    return digest.hexdigest()


def source_image(role):
    supplied = os.environ.get(IMAGE_ENV[role])
    return supplied or (RUNTIME_ANCHOR if role == 'runtime' else IMAGE_ANCHORS[role])


def build(args):
    """Build the Linux rcoder binary from the current source and freeze it into an image.

    The compile runs in a throwaway container through the repository's own dev-hot script, so
    the binary is the artifact `make dev-hot` would run. The receipt records the source
    identity before and after the compile: it can only be written for an unchanged tree.
    """
    repo = Path(args.source_dir or REPO).resolve()
    before = source_identity(repo)
    output = Path(args.binary_dir or tempfile.mkdtemp(prefix='rcoder-reconcile-build-')).resolve()
    output.mkdir(parents=True, exist_ok=True)
    base = subprocess.check_output(
        ['docker', 'image', 'inspect', '--format', '{{.Id}}', args.base_image], text=True).strip()
    if not args.binary:
        docker = ['docker', 'run', '--rm', '-v', f'{repo}:/app/src', '-v', f'{output}:/out',
                  '-e', 'RCODER_DEV_HOT_BIN_PATH=/out/rcoder']
        if args.cache_volumes:
            docker += ['-v', 'rcoder_rcoder-cargo-registry:/root/.cargo/registry',
                       '-v', 'rcoder_rcoder-cargo-git:/root/.cargo/git']
        for extra in args.docker_arg:
            docker += extra.split(' ', 1)
        docker += [args.base_image, 'bash', '/app/src/docker/dev-hot-build.sh', args.features]
        print('building rcoder:', ' '.join(docker), flush=True)
        subprocess.run(docker, check=True)
    binary = Path(args.binary).resolve() if args.binary else output / 'rcoder'
    if not binary.is_file():
        raise ValueError('rcoder binary missing after the build')
    if source_identity(repo) != before:
        raise ValueError('source changed while the rcoder binary was being built')
    digest = sha256_file(binary)
    tag = 'rcoder-e2e-reconcile:' + digest[:12]
    context = output / 'image-context'
    context.mkdir(exist_ok=True)
    staged = context / 'rcoder'
    if not staged.exists() or sha256_file(staged) != digest:
        staged.write_bytes(binary.read_bytes())
    staged.chmod(0o755)
    # The base is a local reference (never pulled): BuildKit resolves a bare `sha256:` ID as a
    # repository name, so the receipt keeps the immutable ID separately.
    (context / 'Dockerfile').write_text(f'FROM {args.base_image}\nCOPY rcoder /app/bin/rcoder\n')
    subprocess.run(['docker', 'build', '--pull=false', '-t', tag, str(context)], check=True,
                   stdout=subprocess.DEVNULL)
    image_id = subprocess.check_output(
        ['docker', 'image', 'inspect', '--format', '{{.Id}}', tag], text=True).strip()
    receipt = {'version': 1, 'source': before,
               'rcoder': {'image_id': image_id, 'binary_sha256': digest, 'tag': tag,
                          'base_image': base, 'features': args.features}}
    path = Path(args.receipt)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(receipt, indent=2))
    print(json.dumps(receipt, indent=2))


def load_receipt():
    """The frozen rcoder image for this run. A build receipt ties the image to the frozen
    source; the image pair of the Turso runtime contract is accepted as a weaker input."""
    path = os.environ.get('E2E_RECONCILE_BUILD_RECEIPT')
    if path:
        receipt = json.loads(Path(path).read_text())
        rcoder = receipt.get('rcoder') or {}
        if receipt.get('version') != 1 or receipt.get('source') != source_identity(REPO):
            raise ValueError('reconcile build receipt does not match the frozen source inputs')
        if not re.fullmatch(r'sha256:[0-9a-f]{64}', str(rcoder.get('image_id', ''))) \
                or not re.fullmatch(r'[0-9a-f]{64}', str(rcoder.get('binary_sha256', ''))):
            raise ValueError('reconcile build receipt needs the immutable rcoder image and binary identity')
        return rcoder['image_id'], rcoder['binary_sha256']
    image = os.environ.get('E2E_TURSO_RUNTIME_IMAGE')
    digest = os.environ.get('E2E_TURSO_BINARY_SHA256', '')
    if image and re.fullmatch(r'[0-9a-f]{64}', digest):
        # Same input contract as turso_compose_runtime: selects an image, does not prove its source.
        return subprocess.check_output(
            ['docker', 'image', 'inspect', '--format', '{{.Id}}', image], text=True).strip(), digest
    raise ValueError('set E2E_RECONCILE_BUILD_RECEIPT from reconcile_runtime_contract.py build '
                     '(or E2E_TURSO_RUNTIME_IMAGE with E2E_TURSO_BINARY_SHA256)')


def http(base, path, body=None, method=None, timeout=120, headers=None):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(base + path, data=data, method=method, headers={
        'Content-Type': 'application/json', **(headers or {})})
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.status, json.load(response)
    except urllib.error.HTTPError as error:
        raw = error.read()
        try:
            return error.code, json.loads(raw)
        except ValueError:
            return error.code, {'raw': raw.decode(errors='replace')[:500]}


def ok(body):
    return body.get('code') == '0000'


def isolated_config(source, images):
    # Replace this complete known section, never a generic "enabled" field. Reclaim is off and
    # the creation protection window is one second: the contract reconciles fresh sandboxes.
    result, count = re.subn(r'(?ms)^cleanup_config:\n.*?(?=^[^ \t#\n]|\Z)',
                            'cleanup_config:\n  enabled: false\n  container_protection_seconds: 1\n\n', source)
    if count != 1:
        raise ValueError('expected exactly one cleanup configuration section')
    for role, anchor in IMAGE_ANCHORS.items():
        token = json.dumps(anchor)
        if token not in result:
            raise ValueError('fixture image anchor missing: ' + anchor)
        result = result.replace(token, json.dumps(images[role]))
    return result


def service_config(root, image, run_id, case_id, socket, config_path, runtime_image):
    environment = {
        'RCODER_PORT': '8090', 'RCODER_USERAPP_STORAGE_BACKEND': 'turso',
        'RCODER_USERAPP_TURSO_PATH': '/app/data/userapp.turso.db',
        'RCODER_USERAPP_RECYCLE_ENABLED': 'false', 'RCODER_AUTO_CLEANUP': 'false',
        'RCODER_WORKSPACE_ROOT': '/app/app-workspace', 'DOCKER_SOCKET_PATH': '/var/run/docker.sock',
        'RUST_LOG': 'info', 'ENABLE_TTYD': 'false',
        'RCODER_PREVIEW_INTERNAL_TOKEN': PREVIEW_TOKEN,
        # 平台运行时镜像：生产实例的期望镜像从这里取。
        'RCODER_RUNTIME_IMAGE_DIGEST': runtime_image,
    }
    mounts = [{'type': 'bind', 'source': str(root / folder), 'target': '/app/' + folder}
              for folder in WORKSPACE_FOLDERS]
    mounts += [{'type': 'bind', 'source': socket, 'target': '/var/run/docker.sock'},
               {'type': 'bind', 'source': str(config_path), 'target': '/app/config.yml', 'read_only': True}]
    return {'services': {'rcoder': {
        'image': image, 'pull_policy': 'never', 'entrypoint': ['/app/bin/rcoder'],
        'command': ['--port', '8090'], 'working_dir': '/app', 'restart': 'no',
        'environment': environment, 'volumes': mounts, 'ports': ['127.0.0.1::8090'],
        'labels': {'rcoder.e2e.run': run_id, 'rcoder.e2e.case': case_id},
    }}}


def pin_images(suffix, run_id):
    """Run-specific tags of the local images. Old and new tags of one role share an image ID:
    the drift is in the reference only, so a restart changes nothing but the container."""
    pinned = {}
    for role in ('web', 'agent', 'runtime'):
        anchor = source_image(role)
        image_id = command('docker', 'image', 'inspect', '--format', '{{.Id}}', anchor)
        # Same repository, different tag: that is what an image upgrade looks like. A different
        # repository would be classified as foreign and left alone.
        tag = f'rcoder-e2e-reconcile/{role}:{run_id[:16]}-{suffix}'
        command('docker', 'tag', image_id, tag)
        pinned[role] = {'tag': tag, 'image_id': image_id, 'source': anchor}
    return pinned


def containers(*selectors):
    args = ['docker', 'ps', '-aq', '--no-trunc']
    for selector in selectors:
        args += ['--filter', 'label=' + selector]
    return command(*args).split()


def inspect(cid):
    return json.loads(command('docker', 'inspect', cid))[0]


def selectors(kind, sandbox):
    if kind == 'prod':
        return ('app-id=' + sandbox['identifier'], 'managed-by=rcoder-app-manager')
    return ('identifier=' + sandbox['identifier'], 'service-type=' + FAMILIES[kind]['service_type'])


def wait_running(kind, sandbox, seconds=180):
    """Exactly one container for this sandbox, and it is running."""
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        ids = containers(*selectors(kind, sandbox))
        if len(ids) == 1:
            row = inspect(ids[0])
            if row['State']['Running']:
                return row
        time.sleep(1)
    raise RuntimeError(f'{sandbox["label"]} did not start (found {len(ids)} containers)')


def data_binds(row, root):
    """Bind mounts whose source is this run's private workspace, minus the per-creation log
    directories under logs/. Docker reports resolved host paths, so the root is resolved too."""
    root = root.resolve()
    logs = str(root / 'logs')
    return sorted((mount['Source'], mount['Destination'], mount['RW']) for mount in row['Mounts']
                  if mount['Type'] == 'bind' and mount['Source'].startswith(str(root) + '/')
                  and not mount['Source'].startswith(logs))


def marker(mount):
    return mount[1].rstrip('/') + '/' + MARKER


def marker_action(cid, mount, text=None):
    """Write (text given) or read the marker inside a container. Written through the bind, it
    lives on the host and must still be there for the next container on the same bind."""
    args = ['docker', 'exec', cid, 'sh', '-c', f'cat {marker(mount)}' if text is None
            else f'printf %s {text} > {marker(mount)}']
    return subprocess.run(args, capture_output=True, text=True, timeout=30).stdout.strip()


def app_stage(base, kind, sandbox):
    """Readiness view of one userapp stage: container status and its latest compute operation."""
    path = f'/api/v1/userapp/{sandbox["identifier"]}/{FAMILIES[kind]["stage"]}/readiness?user_id=' \
        + urllib.parse.quote(sandbox['user'])
    status, body = http(base, path, timeout=15)
    data = body.get('data') if isinstance(body, dict) else None
    if status != 200 or not ok(body) or not isinstance(data, dict):
        raise RuntimeError(f'{sandbox["label"]} readiness HTTP {status}: {str(body)[:300]}')
    container = data.get('container') or {}
    return data, container, (container.get('operation') or {}).get('state')


def settle_app(base, kind, sandbox, seconds):
    """Wait until no compute operation is in flight for this app stage."""
    deadline = time.monotonic() + seconds
    state = None
    while time.monotonic() < deadline:
        _, _, state = app_stage(base, kind, sandbox)
        if state not in ('pending', 'running'):
            return state
        time.sleep(3)
    return state


def restart_all(base, body, seconds=1200):
    """One restart-all call. A dry run returns the plan; an execution is polled to its end."""
    status, response = http(base, '/computer/pod/restart-all', body, timeout=120)
    if not ok(response) or not isinstance(response.get('data'), dict):
        raise RuntimeError(f'restart-all HTTP {status}: {str(response)[:400]}')
    data = response['data']
    if body.get('dry_run') is not False:
        return status, data
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        _, response = http(base, '/computer/pod/restart-all/operations/' + urllib.parse.quote(data['operation_id']), timeout=30)
        if not ok(response):
            raise RuntimeError('operation query failed: ' + str(response.get('code')))
        data = response['data']
        if data['status'] != 'running':
            break
        time.sleep(3)
    return status, data


def by_identifier(data):
    return {item['identifier']: item for item in data['items']}


def save_json(path, value):
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False))


def cleanup(root, run_id, case_id, existing_ids=()):
    """Reclaim this case's isolated control plane and its sandboxes. Data and evidence stay;
    the daily Compose services are never addressed."""
    receipt_path = root / 'ownership.json'
    receipt = json.loads(receipt_path.read_text())
    project = receipt['project']
    if (receipt['run_id'] != run_id or receipt['case_id'] != case_id
            or not re.fullmatch(PROJECT_PREFIX + r'[0-9a-f]{16}', project)
            or Path(receipt['root']).resolve() != root.resolve()):
        raise ValueError('reconcile runtime receipt ownership mismatch')
    result = {'ok': True, 'project': project, 'retained_data': str(root / 'data')}
    if not receipt.get('creation_started'):
        for tag in receipt.get('tags', []):
            subprocess.run(['docker', 'rmi', tag], capture_output=True)
        remove_private_config(receipt)
        return result
    compose = ['docker', 'compose', '-p', project, '-f', str(root / 'compose.json')]
    running = command('docker', 'ps', '-q', '--filter', 'label=com.docker.compose.project=' + project).split()
    # Sandboxes go first, through the platform that owns them, while it still runs.
    if len(running) == 1 and receipt.get('base'):
        base = receipt['base']
        for sandbox in receipt.get('sandboxes', []):
            if FAMILIES[sandbox['kind']]['stage'] is None:
                try:
                    http(base, '/computer/pod/stop', {'user_id': sandbox['user'], 'project_id': sandbox['project'],
                                                      'service_type': FAMILIES[sandbox['kind']]['service_type']}, timeout=60)
                except (OSError, ValueError, RuntimeError, subprocess.SubprocessError):
                    result['ok'] = False
                    result['detail'] = 'agent stop through the isolated platform failed'
        for app in receipt.get('applications', []):
            try:
                status, body = http(base, '/api/v1/userapp/' + app['app_id'] + '/delete/app',
                                    {'user_id': app['user'], 'lifecycle_id': app['lifecycle_id'],
                                     'request_id': 'cleanup-' + case_id + '-' + app['app_id']}, timeout=120)
                if status != 200 or not ok(body):
                    result['ok'] = False
                    result['detail'] = 'application deletion through the isolated platform failed'
            except (OSError, ValueError, RuntimeError, subprocess.SubprocessError):
                result['ok'] = False
                result['detail'] = 'application deletion through the isolated platform failed'
    for cid in command(*compose, 'ps', '-aq', '--no-trunc').split():
        row = inspect(cid)
        save_json(root / (cid[:64] + '-identity.json'), {key: row[key] for key in ('Id', 'Image', 'State')})
        try:
            (root / (cid[:64] + '-logs.txt')).write_text(command('docker', 'logs', '--tail', '3000', cid))
        except subprocess.CalledProcessError as error:
            raise RuntimeError('reconcile controller log capture failed') from error
    command(*compose, 'down', '--remove-orphans')
    # Whatever the platform could not reclaim itself: only containers that carry this case's
    # identifiers, and never anything that existed before the run.
    for sandbox in receipt.get('sandboxes', []):
        for cid in containers(*selectors(sandbox['kind'], sandbox)):
            if cid not in existing_ids:
                command('docker', 'rm', '-f', cid)
    remaining = {sandbox['label']: len(containers(*selectors(sandbox['kind'], sandbox)))
                 for sandbox in receipt.get('sandboxes', [])}
    if any(remaining.values()):
        result.update(ok=False, detail='sandbox containers remain after cleanup: ' + json.dumps(remaining))
    if command('docker', 'ps', '-aq', '--filter', 'label=com.docker.compose.project=' + project):
        result.update(ok=False, detail='isolated rcoder project containers remain')
    for tag in receipt.get('tags', []):
        subprocess.run(['docker', 'rmi', tag], capture_output=True)
    # The private configuration copy holds whatever docker/config.yml holds; it leaves with the plane.
    remove_private_config(receipt)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='action', required=True)
    build_parser = commands.add_parser('build', help='compile rcoder and freeze it into an image with a receipt')
    build_parser.add_argument('--receipt', required=True, type=Path)
    build_parser.add_argument('--base-image', default=os.environ.get('RCODER_IMAGE', 'dev-master-rcoder:latest'))
    build_parser.add_argument('--features', default='otel,debug,hotpath,dial9')
    build_parser.add_argument('--source-dir', help='frozen source root built and recorded in the receipt')
    build_parser.add_argument('--binary', help='skip the compile and freeze this already built Linux rcoder binary')
    build_parser.add_argument('--binary-dir', type=Path)
    build_parser.add_argument('--cache-volumes', action='store_true',
                              help='reuse the daily Compose cargo cache volumes (serialise with make dev-hot)')
    build_parser.add_argument('--docker-arg', action='append', default=[],
                              help='extra docker run arguments, e.g. -v or -e for a private registry cache')
    commands.add_parser('run', help='execute the contract under the strict launcher')
    args = parser.parse_args()
    if args.action == 'build':
        build(args)
        return 0

    directory = Path(os.environ['E2E_REPORT_DIR']) / CASE_DIR
    directory.mkdir(parents=True, exist_ok=False)
    run_id, case_id = os.environ['E2E_RUN_ID'], os.environ['E2E_CASE_ID']
    assertions = []

    def record(name, passed, detail=''):
        assertions.append({'name': name, 'ok': bool(passed), 'detail': str(detail)[:4000]})
        save_json(directory / 'assertions.json', assertions)

    root = directory / 'runtime'
    root.mkdir()
    token = case_id[:10]
    # Identifiers embed the case token: nothing else on this daemon can carry them, and the
    # launcher's reserved-name fallback recognises the builder and production containers.
    sandboxes = [{'kind': 'computer', 'identifier': f'rc{index}{token}', 'user': f'rc{index}{token}',
                  'project': f'rc{index}{token}-proj', 'label': f'computer agent {index}'}
                 for index in range(COMPUTER_USERS)]
    sandboxes += [
        {'kind': 'web', 'identifier': 'rw' + token, 'user': 'rw' + token, 'project': 'rw' + token,
         'label': 'web agent'},
        {'kind': 'builder', 'identifier': 'rd' + token, 'user': 'rd' + token, 'project': 'rd' + token,
         'label': 'userapp builder'},
        {'kind': 'prod', 'identifier': 'rp' + token, 'user': 'rp' + token, 'project': 'rp' + token,
         'label': 'userapp production instance'},
    ]
    identifiers = [sandbox['identifier'] for sandbox in sandboxes]
    receipt = {'root': str(root.resolve()), 'run_id': run_id, 'case_id': case_id,
               'project': PROJECT_PREFIX + uuid.uuid4().hex[:16], 'sandboxes': sandboxes,
               'applications': [], 'tags': []}
    receipt_path = root / 'ownership.json'

    def save():
        receipt_path.write_text(json.dumps(receipt, indent=2))

    save()

    def start_controller(compose):
        """(Re)create the isolated rcoder from compose.json and wait until it answers."""
        command(*compose, 'up', '-d', '--force-recreate', '--no-build', '--pull', 'never')
        receipt['base'] = 'http://' + command(*compose, 'port', 'rcoder', '8090')
        save()
        wait_ready(receipt['base'])
        return receipt['base']

    try:
        image_id, binary_sha256 = load_receipt()
        record('build receipt matches the frozen source', True)
        controller_hash = command('docker', 'run', '--rm', '--entrypoint', 'sha256sum', image_id, '/app/bin/rcoder').split()[0]
        if controller_hash != binary_sha256:
            raise RuntimeError('image rcoder binary does not match the accepted build artifact')
        record('isolated rcoder image binary matches the receipt', True)

        old, new = pin_images('old', run_id), pin_images('new', run_id)
        receipt['tags'] = [pinned['tag'] for pinned in (*old.values(), *new.values())]
        save()
        record('old and new image tags resolve to the same image IDs',
               all(old[role]['image_id'] == new[role]['image_id'] for role in old))

        source = (REPO / 'docker/config.yml').read_text()
        # Configuration can contain credentials. Keep its private copy out of the report tree.
        private = Path(tempfile.mkdtemp(prefix=receipt['project'] + '-config-'))
        config_file = private / 'config.yml'
        config_file.write_text(isolated_config(source, {'web': old['web']['tag'], 'agent': old['agent']['tag']}))
        config_file.chmod(0o600)
        receipt['private_config'] = str(config_file)
        config = service_config(root.resolve(), image_id, run_id, case_id,
                                os.environ.get('DOCKER_SOCKET_PATH', '/var/run/docker.sock'), config_file,
                                old['runtime']['tag'])
        for mount in config['services']['rcoder']['volumes']:
            if not mount.get('read_only') and mount['source'].startswith(str(root.resolve()) + '/'):
                Path(mount['source']).mkdir(parents=True, exist_ok=True)
        save_json(root / 'compose.json', config)
        compose = ['docker', 'compose', '-p', receipt['project'], '-f', str(root / 'compose.json')]
        receipt['creation_started'] = True
        save()
        base = start_controller(compose)
        record('isolated rcoder healthy on the previous configuration', True)

        for sandbox in sandboxes:
            kind = sandbox['kind']
            if kind in ('computer', 'web'):
                status, body = http(base, '/computer/pod/ensure', {
                    'user_id': sandbox['user'], 'project_id': sandbox['project'],
                    **({} if kind == 'computer' else {'service_type': 'web-agent-runner'})}, timeout=300)
            elif kind == 'builder':
                status, body = http(base, '/api/v1/userapp/workspace', {'app_id': sandbox['identifier'], 'user_id': sandbox['user']},
                                    headers={'X-App-Id': sandbox['identifier'], 'X-Service-Type': 'userapp',
                                             'X-User-Id': sandbox['user']}, timeout=300)
            else:
                status, body = http(base, '/api/v1/userapp/' + sandbox['identifier'] + '/start',
                                    {'user_id': sandbox['user'], 'request_id': 'base-' + uuid.uuid4().hex}, timeout=330)
            if status not in (200, 202) or not ok(body):
                raise RuntimeError(f'{sandbox["label"]} creation HTTP {status}: {str(body)[:300]}')
            if FAMILIES[kind]['stage']:
                status, body = http(base, '/api/v1/userapp/' + sandbox['identifier'] + '/lifecycle?user_id='
                                    + urllib.parse.quote(sandbox['user']), timeout=30)
                lifecycle = (body.get('data') or {}).get('lifecycle_id')
                if status != 200 or not lifecycle:
                    raise RuntimeError(f'{sandbox["label"]} lifecycle HTTP {status}: {str(body)[:300]}')
                receipt['applications'].append({'app_id': sandbox['identifier'], 'user': sandbox['user'],
                                                'lifecycle_id': lifecycle})
                save()
            record(f'{sandbox["label"]} created', True)

        created = {}
        for sandbox in sandboxes:
            row = wait_running(sandbox['kind'], sandbox)
            created[sandbox['identifier']] = row
            save_json(root / (sandbox['kind'] + '-before.json'),
                      {'Id': row['Id'], 'Image': row['Config'].get('Image'), 'Mounts': row['Mounts']})
            if row['Config'].get('Image') != old[FAMILIES[sandbox['kind']]['role']]['tag']:
                raise RuntimeError(f'{sandbox["label"]} runs {row["Config"].get("Image")} instead of the previous image')
        record('every sandbox runs on the previous image', True)
        # Sandbox names survive a reconcile (the reference changes, the name does not).
        receipt['sandbox_names'] = sorted(row['Name'].lstrip('/') for row in created.values())
        save()
        # A creation operation still in flight fences the app against a restart: wait it out.
        settled = {sandbox['label']: settle_app(base, sandbox['kind'], sandbox, 420)
                   for sandbox in sandboxes if FAMILIES[sandbox['kind']]['stage']}
        save_json(root / 'settled-before.json', settled)
        if any(state not in (None, 'succeeded') for state in settled.values()):
            raise RuntimeError(f'userapp creation operations did not settle: {settled}')

        binds = {key: data_binds(row, root) for key, row in created.items()}
        for key, row in created.items():
            for mount in binds[key]:
                if mount[2]:
                    marker_action(row['Id'], mount, run_id)
        visible = {key: all(marker_action(row['Id'], mount) == run_id for mount in binds[key] if mount[2])
                   for key, row in created.items()}
        record('marker files are visible inside every sandbox through its data mounts',
               all(binds[key] for key in binds) and all(visible.values()),
               json.dumps({key: len(mounts) for key, mounts in binds.items()}))

        _, plan = restart_all(base, {'identifiers': identifiers})
        items = by_identifier(plan)
        save_json(root / 'dry-run-before.json', plan)
        record('dry run before the upgrade reports every sandbox current',
               set(items) == set(identifiers)
               and all(item['state'] == 'current' and item['action'] == 'skip_aligned'
                       and item['kind'] == 'container' and item['claim'] is None and item['mounts']
                       for item in items.values()),
               json.dumps({key: (item['state'], item['action'], item['reason']) for key, item in items.items()}))
        first_record = plan['operation_id']

        # The upgrade: identical binaries under new references, and a fresh rcoder process whose
        # in-memory registry no longer knows these sandboxes.
        config_file.write_text(isolated_config(source, {'web': new['web']['tag'], 'agent': new['agent']['tag']}))
        config['services']['rcoder']['environment']['RCODER_RUNTIME_IMAGE_DIGEST'] = new['runtime']['tag']
        save_json(root / 'compose.json', config)
        base = start_controller(compose)
        record('isolated rcoder healthy on the new configuration', True)

        _, plan = restart_all(base, {'identifiers': identifiers})
        items = by_identifier(plan)
        save_json(root / 'dry-run-after-upgrade.json', plan)
        record('dry run after the upgrade reports every sandbox stale and idle',
               set(items) == set(identifiers)
               and all(item['state'] == 'stale' and item['action'] == 'reconcile' and item['busy'] == 'idle'
                       for item in items.values())
               and plan['target_images'] == {'computer-agent-runner': new['agent']['tag'],
                                             'web-agent-runner': new['web']['tag'],
                                             'user-app-builder': new['agent']['tag'],
                                             'user-app': new['runtime']['tag']},
               json.dumps({key: (item['state'], item['action'], item['busy'], item['reason'])
                           for key, item in items.items()}))
        status, _ = http(base, '/computer/pod/restart-all/operations/' + urllib.parse.quote(first_record), timeout=30)
        record('the in-memory record of the previous rcoder process is gone', status == 404, f'HTTP {status}')

        status, executed = restart_all(base, {'dry_run': False, 'identifiers': identifiers})
        save_json(root / 'execution.json', executed)
        record('execution is accepted with an operation id', status == 202 and bool(executed.get('operation_id')))
        items = by_identifier(executed)
        record('execution succeeds and reports every sandbox restarted',
               executed['status'] == 'succeeded' and set(items) == set(identifiers)
               and all(item['outcome'] == 'restarted' and item['image_before'] != item['image_after']
                       for item in items.values()),
               json.dumps({key: (item['outcome'], item['reason']) for key, item in items.items()}))

        after = {}
        for sandbox in sandboxes:
            row = wait_running(sandbox['kind'], sandbox)
            after[sandbox['identifier']] = row
            save_json(root / (sandbox['kind'] + '-after.json'),
                      {'Id': row['Id'], 'Image': row['Config'].get('Image'), 'Mounts': row['Mounts']})
            record(f'{sandbox["label"]} is a new container on the new image over the same data mounts',
                   row['Id'] != created[sandbox['identifier']]['Id']
                   and row['Config'].get('Image') == new[FAMILIES[sandbox['kind']]['role']]['tag']
                   and data_binds(row, root) == binds[sandbox['identifier']],
                   json.dumps({'image': row['Config'].get('Image'), 'mounts_before': binds[sandbox['identifier']],
                               'mounts_after': data_binds(row, root)}))
        counts = {sandbox['label']: len(containers(*selectors(sandbox['kind'], sandbox))) for sandbox in sandboxes}
        record('no sandbox is left with a second container', all(count == 1 for count in counts.values()), json.dumps(counts))
        survived = {key: all(marker_action(row['Id'], mount) == run_id for mount in binds[key] if mount[2])
                    for key, row in after.items()}
        record('marker files survived every restart', all(survived.values()), json.dumps(survived))

        _, plan = restart_all(base, {'identifiers': identifiers})
        items = by_identifier(plan)
        save_json(root / 'dry-run-after-reconcile.json', plan)
        record('dry run after the reconcile reports every sandbox current',
               all(item['state'] == 'current' and item['action'] == 'skip_aligned' for item in items.values()),
               json.dumps({key: (item['state'], item['action']) for key, item in items.items()}))
        # 任务状态只为要追平的沙箱查。把已对齐的也列为候选（只演练），才看得出每个 agent 在重启之后应答。
        _, plan = restart_all(base, {'identifiers': identifiers, 'only_drifted': False})
        items = by_identifier(plan)
        save_json(root / 'dry-run-answering.json', plan)
        record('every agent answers its task-state query after the restart',
               all(item['state'] == 'current' and item['action'] == 'reconcile' and item['busy'] == 'idle'
                   for item in items.values()),
               json.dumps({key: (item['state'], item['action'], item['busy'], item['reason'])
                           for key, item in items.items()}))
        views = {sandbox['label']: app_stage(base, sandbox['kind'], sandbox)[:3]
                 for sandbox in sandboxes if FAMILIES[sandbox['kind']]['stage']}
        save_json(root / 'readiness-after.json', views)
        record('userapp sandboxes are running with no operation in flight after their restarts',
               all(container.get('status') == 'running' and state in (None, 'succeeded')
                   for _, container, state in views.values()), json.dumps(views, default=str))

        # A second, cheap drift: the agent image moves back to the old reference, so the two
        # computer agents (and the builder, which shares that image) are behind again.
        config_file.write_text(isolated_config(source, {'web': new['web']['tag'], 'agent': old['agent']['tag']}))
        base = start_controller(compose)
        computer = [sandbox['identifier'] for sandbox in sandboxes if sandbox['kind'] == 'computer']
        _, limited = restart_all(base, {'dry_run': False, 'identifiers': computer, 'limit': 1})
        items = by_identifier(limited)
        save_json(root / 'execution-limited.json', limited)
        record('limit restarts one named sandbox and leaves the other pending',
               limited['status'] == 'incomplete'
               and sorted(item['outcome'] for key, item in items.items() if key in computer) == ['pending', 'restarted']
               and all(item['action'] == 'skip_not_selected' for key, item in items.items() if key not in computer),
               json.dumps({key: (item['action'], item['outcome']) for key, item in items.items()}))
        _, rest = restart_all(base, {'dry_run': False, 'identifiers': identifiers})
        items = by_identifier(rest)
        save_json(root / 'execution-rest.json', rest)
        record('a later run reconciles the sandbox the limit left pending and nothing already current',
               rest['status'] == 'succeeded'
               and sorted(item['outcome'] for item in items.values())
               == ['restarted', 'restarted', 'skipped', 'skipped', 'skipped'],
               json.dumps({key: (item['action'], item['outcome']) for key, item in items.items()}))
        _, plan = restart_all(base, {'identifiers': identifiers})
        record('every sandbox is back on the configured image',
               all(item['state'] == 'current' for item in plan['items']))
    except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
        # Do not include raw CLI stderr or URLs which may contain credentials.
        detail = type(error).__name__ if isinstance(error, (OSError, subprocess.SubprocessError)) \
            else type(error).__name__ + ': ' + str(error)
        record('reconcile runtime execution', False, detail)
    finally:
        try:
            result = cleanup(root, run_id, case_id, json.loads(os.environ.get('E2E_EXISTING_CONTAINER_IDS', '[]')))
            save_json(root / 'cleanup.json', result)
            record('owned cleanup', result.get('ok') is True, result.get('detail', ''))
        except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
            record('owned cleanup', False, type(error).__name__)
    return int(not assertions or any(not item['ok'] for item in assertions))


if __name__ == '__main__':
    raise SystemExit(main())
