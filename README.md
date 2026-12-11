Bin - Information

Bin is a Package Manager running in ADB, seperate from pm (bin and pm are unrelated, pm is for Android apps while bin is a package manager for binaries not apps), bin creates /data/user_de/0/com.android.shell/files/bin, /data/user_de/0/com.android.shell/files/share and /data/user_de/0/com.android.shell/files/etc & installs packages to /data/user_de/0/com.android.shell/files/bin

How to use

Download bin, copy it as /data/user_de/0/com.android.shell/files/bin/bin, add to $PATH and optionally add /data/user_de/0/com.android.shell/ as $ADBHOME, make sure the $PATH env variable is always applied

what I use (Termux)

bashrc:

```bash
rish() {
  if [ $# -eq 0 ]; then
    ~/rish -c 'ENV=/data/user_de/0/com.android.shell/.mkshrc exec sh -i'
  else
    ~/rish -c ". /data/user_de/0/com.android.shell/.mkshrc; $*"
  fi
}
```

mkshrc in /data/user_de/0/com.android.shell/:


```sh
. /system/etc/mkshrc
export ADBHOME=/data/user_de/0/com.android.shell
export PATH=$ADBHOME/files/bin:$PATH
```

Note: you can copy both if you wanna, they're not required, the only important one is the PATH one, you have to add the function that gives adb and then create a .mkshrc anywhere you want & tell adb to source it, the .mkshrc itself needs the PATH in it
