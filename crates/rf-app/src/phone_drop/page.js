// Phone Drop's page. It only talks to the PC that served it (the server's Content-Security-Policy allows nothing else), and every
// text from the PC is put on the page as text, never as markup.
(function () {
  "use strict";
  var $ = function (id) { return document.getElementById(id); };
  var queue = [];
  var busy = false;
  var lastText = 0;
  var failures = 0;

  function size(n) {
    var u = ["B", "KB", "MB", "GB"];
    var i = 0;
    while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
    return (i === 0 ? n : n.toFixed(1)) + " " + u[i];
  }

  function row(list) {
    var li = document.createElement("li");
    list.appendChild(li);
    return li;
  }

  function line(parent, cls, text) {
    var s = document.createElement("span");
    s.className = cls;
    s.textContent = text;
    parent.appendChild(s);
    return s;
  }

  // ---------------------------------------------------------------- sending files, one at a time with their progress

  function add(files) {
    for (var i = 0; i < files.length; i++) {
      var li = row($("uploads"));
      line(li, "name", files[i].name);
      var bar = document.createElement("progress");
      bar.max = 1; bar.value = 0;
      li.appendChild(bar);
      var note = line(li, "muted", "Waiting · " + size(files[i].size));
      queue.push({ file: files[i], bar: bar, note: note });
    }
    next();
  }

  function next() {
    if (busy || queue.length === 0) return;
    busy = true;
    var job = queue.shift();
    var xhr = new XMLHttpRequest();
    xhr.open("PUT", "upload?name=" + encodeURIComponent(job.file.name));
    xhr.upload.onprogress = function (e) {
      if (e.lengthComputable) {
        job.bar.value = e.loaded / e.total;
        job.note.textContent = size(e.loaded) + " of " + size(e.total);
      }
    };
    xhr.onload = function () {
      if (xhr.status === 200) {
        job.bar.value = 1;
        var saved = "";
        try { saved = JSON.parse(xhr.responseText).name; } catch (e) { saved = job.file.name; }
        job.note.textContent = "Saved on the PC as " + saved;
      } else {
        job.note.textContent = "Not saved (" + xhr.status + " " + xhr.responseText + ")";
      }
      busy = false; next();
    };
    xhr.onerror = function () {
      job.note.textContent = "Not saved: the PC did not answer";
      busy = false; next();
    };
    xhr.send(job.file);
  }

  $("pick").addEventListener("change", function () {
    add(this.files);
    this.value = "";
  });
  var drop = $("drop");
  drop.addEventListener("dragover", function (e) { e.preventDefault(); drop.classList.add("over"); });
  drop.addEventListener("dragleave", function () { drop.classList.remove("over"); });
  drop.addEventListener("drop", function (e) {
    e.preventDefault(); drop.classList.remove("over");
    if (e.dataTransfer && e.dataTransfer.files) add(e.dataTransfer.files);
  });

  // ---------------------------------------------------------------- text, both ways

  $("send-text").addEventListener("click", function () {
    var t = $("text").value;
    if (!t.trim()) return;
    var btn = this;
    btn.disabled = true;
    var xhr = new XMLHttpRequest();
    xhr.open("POST", "text");
    xhr.setRequestHeader("Content-Type", "text/plain; charset=utf-8");
    xhr.onload = function () {
      btn.disabled = false;
      if (xhr.status === 204) {
        $("text").value = "";
        $("text-status").textContent = "Sent. It is on the PC's clipboard.";
      } else {
        $("text-status").textContent = "Not sent (" + xhr.status + ")";
      }
    };
    xhr.onerror = function () { btn.disabled = false; $("text-status").textContent = "Not sent: the PC did not answer"; };
    xhr.send(t);
  });

  // (a page on plain HTTP has no navigator.clipboard: the selection and the copy command work in Safari and Chrome)
  $("copy").addEventListener("click", function () {
    var area = $("pc-text");
    var done = false;
    area.removeAttribute("readonly");
    area.focus();
    area.setSelectionRange(0, area.value.length);
    try { done = document.execCommand("copy"); } catch (e) { done = false; }
    area.setAttribute("readonly", "");
    $("copy-status").textContent = done ? "Copied." : "Select the text above and copy it.";
  });

  // ---------------------------------------------------------------- what the PC offers, asked every two seconds

  function show(s) {
    $("pc").textContent = s.pc + " · saves into " + s.folder;
    $("dest").textContent = "They are saved in “" + s.folder + "” on " + s.pc + ".";
    var hasText = s.text && s.text.value;
    var hasFiles = s.files && s.files.length > 0;
    $("from-pc").hidden = !(hasText || hasFiles);
    $("pc-text-box").hidden = !hasText;
    if (hasText && s.text.id !== lastText) {
      lastText = s.text.id;
      $("pc-text").value = s.text.value;
      $("copy-status").textContent = "";
    }
    var list = $("files");
    while (list.firstChild) list.removeChild(list.firstChild);
    (s.files || []).forEach(function (f) {
      var li = row(list);
      var a = document.createElement("a");
      a.href = "file/" + encodeURIComponent(f.id);
      a.setAttribute("download", f.name);
      a.textContent = f.name;
      li.appendChild(a);
      line(li, "muted", size(f.size));
    });
  }

  function poll() {
    if (document.hidden) { setTimeout(poll, 2000); return; }
    var xhr = new XMLHttpRequest();
    xhr.open("GET", "state");
    xhr.timeout = 8000;
    xhr.onload = function () {
      if (xhr.status === 200) {
        failures = 0;
        $("offline").hidden = true;
        try { show(JSON.parse(xhr.responseText)); } catch (e) { /* a broken answer: the next one */ }
      } else {
        failures++;
      }
      $("offline").hidden = failures < 2;
      setTimeout(poll, 2000);
    };
    xhr.onerror = xhr.ontimeout = function () {
      failures++;
      $("offline").hidden = failures < 2;
      setTimeout(poll, 3000);
    };
    xhr.send();
  }
  poll();
})();
