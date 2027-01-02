import os, shutil, subprocess, sys

app_dir = sys.argv[1]
fw_dir = os.path.join(app_dir, "Contents", "Frameworks")
targets = [
    os.path.join(app_dir, "Contents", "Resources", "bin", "cdirip"),
    os.path.join(app_dir, "Contents", "Resources", "bin", "chdman"),
]

def get_deps(p):
    out = subprocess.check_output(["otool", "-L", p], text=True)
    return [
        l.strip().split(" (")[0]
        for l in out.splitlines()[1:]
        if l.strip().startswith(("/opt/homebrew/", "/usr/local/"))
    ]

seen, q = set(), list(targets)
while q:
    curr = q.pop(0)
    is_bin = "/Resources/bin/" in curr
    for dep in get_deps(curr):
        base = os.path.basename(dep)
        dest = os.path.join(fw_dir, base)
        if base not in seen:
            seen.add(base)
            shutil.copy2(dep, dest)
            os.chmod(dest, 0o755)
            subprocess.run(["install_name_tool", "-id", f"@loader_path/{base}", dest], check=True)
            q.append(dest)
        ref = f"@executable_path/../../Frameworks/{base}" if is_bin else f"@loader_path/{base}"
        subprocess.run(["install_name_tool", "-change", dep, ref, curr], check=True)

print("Relinked dylibs:", sorted(seen))
