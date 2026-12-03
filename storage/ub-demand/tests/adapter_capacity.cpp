// Build actual adapter against the isolated fixture; never deploy this test.
// g++ -std=c++17 -I storage/ub-demand/tests/mock-sdk -pthread
//   storage/ub-demand/tests/adapter_capacity.cpp -o /private/adapter-capacity
#include "../sdk_adapter.cpp"
#include <cassert>
#include <string>
#include <vector>
int main() {
    constexpr uint64_t bytes=4ULL*1024*1024;
    std::vector<std::string> names;std::vector<int> handles;
    for(unsigned i=0;i<130;++i) {
        char name[48];std::snprintf(name,sizeof(name),"aenv_%032x",i);names.emplace_back(name);
        assert(aenv_ub_allocate(name,bytes)==0);
        int handle=0;uint64_t coverage=0;
        assert(aenv_ub_map(name,bytes,1,&handle,&coverage)==0);
        assert(handle==static_cast<int>(i+1) && coverage==bytes);handles.push_back(handle);
        unsigned char value=static_cast<unsigned char>(i);
        assert(aenv_ub_write(handle,0,&value,1)==0);
    }
    for(unsigned i=0;i<130;++i) {
        unsigned char value=0;
        assert(aenv_ub_read(handles[i],0,&value,1)==0 && value==static_cast<unsigned char>(i));
    }
    assert(aenv_ub_finalize()==9005);
    assert(aenv_ub_unmap(handles[64])==0 && aenv_ub_deallocate(names[64].c_str())==0);
    names[64]="aenv_ffffffffffffffffffffffffffffffff";
    assert(aenv_ub_allocate(names[64].c_str(),bytes)==0);
    uint64_t coverage=0;int replacement=0;
    assert(aenv_ub_map(names[64].c_str(),bytes,1,&replacement,&coverage)==0 && replacement==65);
    handles[64]=replacement;
    for(unsigned i=0;i<130;++i) {
        assert(aenv_ub_unmap(handles[i])==0 && aenv_ub_deallocate(names[i].c_str())==0);
    }
    assert(aenv_ub_finalize()==0);
}
